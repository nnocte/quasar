use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload_offset: usize,
}

#[derive(Debug, Clone)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub nal_count: usize,
    pub timestamp: u32,
    pub is_keyframe: bool,
}

impl AccessUnit {
    pub fn from_nals(nals: Vec<Vec<u8>>, timestamp: u32, is_keyframe: bool) -> Self {
        let total = nals.iter().map(|n| n.len() + 4).sum();
        let mut data = Vec::with_capacity(total);
        let nal_count = nals.len();
        for nal in &nals {
            data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            data.extend_from_slice(nal);
        }
        Self { data, nal_count, timestamp, is_keyframe }
    }

    pub fn sample_data(&self) -> &[u8] {
        &self.data
    }
}

const REORDER_WINDOW: usize = 64;
pub const REORDER_STALL_TIMEOUT: Duration = Duration::from_millis(7);

#[derive(Debug, Clone)]
struct BufferedPacket {
    header: RtpHeader,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReorderStats {
    pub gaps_opened: u64,
    pub gaps_healed: u64,
    pub late_packets: u64,
}

enum ReorderEvent {
    GapOpened,
    GapHealed,
    LatePacket,
}

impl ReorderStats {
    #[cold]
    fn record(&mut self, event: ReorderEvent) {
        match event {
            ReorderEvent::GapOpened => self.gaps_opened += 1,
            ReorderEvent::GapHealed => self.gaps_healed += 1,
            ReorderEvent::LatePacket => self.late_packets += 1,
        }
    }
}

#[derive(Debug, Default)]
struct ReorderQueue {
    expected_seq: Option<u16>,
    last_in_order_ts: Option<u32>,
    last_in_order_marker: bool,
    slots: Vec<Option<BufferedPacket>>,
    buffered_count: usize,
    gap_origin_ts: Option<u32>,
    gap_opened_at: Option<Instant>,
}

enum OrderedItem<'a> {
    Borrowed(RtpHeader, &'a [u8]),
    Owned(BufferedPacket),
    Gap(u32),
    Event(ReorderEvent),
}

impl ReorderQueue {
    #[inline]
    fn ensure_slots(&mut self) {
        if self.slots.len() < REORDER_WINDOW {
            self.slots.resize_with(REORDER_WINDOW, || None);
        }
    }

    #[inline]
    fn stall_deadline(&self) -> Option<Instant> {
        self.gap_opened_at.map(|opened| opened + REORDER_STALL_TIMEOUT)
    }

    fn flush_if_stalled<'a, F>(&mut self, now: Instant, mut deliver: F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        let Some(opened) = self.gap_opened_at else {
            return;
        };
        if now.saturating_duration_since(opened) >= REORDER_STALL_TIMEOUT {
            self.force_advance_past_gap(now, &mut deliver);
        }
    }

    fn push<'a, F>(&mut self, header: RtpHeader, payload: &'a [u8], mut deliver: F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        let Some(expected) = self.expected_seq else {
            self.expected_seq = Some(header.sequence.wrapping_add(1));
            self.last_in_order_ts = Some(header.timestamp);
            self.last_in_order_marker = header.marker;
            deliver(OrderedItem::Borrowed(header, payload));
            return;
        };

        let diff = header.sequence.wrapping_sub(expected) as i16;
        if diff < 0 {
            deliver(OrderedItem::Event(ReorderEvent::LatePacket));
            return;
        }
        if diff == 0 {
            self.expected_seq = Some(expected.wrapping_add(1));
            self.last_in_order_ts = Some(header.timestamp);
            self.last_in_order_marker = header.marker;
            deliver(OrderedItem::Borrowed(header, payload));
            if self.buffered_count > 0 {
                self.drain_ready(&mut deliver);
                if self.buffered_count == 0 {
                    self.gap_origin_ts = None;
                    self.gap_opened_at = None;
                    deliver(OrderedItem::Event(ReorderEvent::GapHealed));
                } else if self.last_in_order_marker {
                    deliver(OrderedItem::Event(ReorderEvent::GapHealed));
                    self.refresh_gap_origin(Instant::now(), &mut deliver);
                }
            }
            return;
        }

        let offset = diff as usize;
        if offset < REORDER_WINDOW {
            let now = Instant::now();
            self.ensure_slots();
            let idx = (header.sequence as usize) & (REORDER_WINDOW - 1);
            let already = self.slots[idx]
                .as_ref()
                .map(|p| p.header.sequence == header.sequence)
                .unwrap_or(false);
            if !already {
                if self.slots[idx].is_none() {
                    self.buffered_count += 1;
                }
                if self.gap_origin_ts.is_none() {
                    deliver(OrderedItem::Event(ReorderEvent::GapOpened));
                    let origin_ts = if self.last_in_order_marker {
                        header.timestamp
                    } else {
                        self.last_in_order_ts.unwrap_or(header.timestamp)
                    };
                    self.gap_origin_ts = Some(origin_ts);
                    self.gap_opened_at = Some(now);
                }
                self.slots[idx] = Some(BufferedPacket { header, payload: payload.to_vec() });
            }
            let newer_frame_done = self
                .gap_origin_ts
                .map(|gts| header.timestamp != gts && header.marker)
                .unwrap_or(false);
            let timed_out = self
                .gap_opened_at
                .map(|opened| now.saturating_duration_since(opened) >= REORDER_STALL_TIMEOUT)
                .unwrap_or(false);
            if newer_frame_done || timed_out {
                self.force_advance_past_gap(now, &mut deliver);
            }
            return;
        }

        self.force_jump_to(header, payload, &mut deliver);
    }

    fn drain_ready<'a, F>(&mut self, deliver: &mut F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        if self.slots.is_empty() {
            return;
        }
        while let Some(exp) = self.expected_seq {
            let idx = (exp as usize) & (REORDER_WINDOW - 1);
            let matches = self.slots[idx]
                .as_ref()
                .map(|p| p.header.sequence == exp)
                .unwrap_or(false);
            if !matches {
                break;
            }
            let pkt = self.slots[idx].take().unwrap();
            self.buffered_count = self.buffered_count.saturating_sub(1);
            self.expected_seq = Some(exp.wrapping_add(1));
            self.last_in_order_ts = Some(pkt.header.timestamp);
            self.last_in_order_marker = pkt.header.marker;
            deliver(OrderedItem::Owned(pkt));
        }
    }

    fn has_newer_completed_frame(&self, gap_ts: u32) -> bool {
        if self.buffered_count == 0 || self.slots.is_empty() {
            return false;
        }
        let Some(mut cur) = self.expected_seq else { return false };
        for _ in 0..REORDER_WINDOW {
            let idx = (cur as usize) & (REORDER_WINDOW - 1);
            if let Some(pkt) = &self.slots[idx] {
                if pkt.header.sequence == cur && pkt.header.timestamp != gap_ts && pkt.header.marker {
                    return true;
                }
            }
            cur = cur.wrapping_add(1);
        }
        false
    }

    fn force_advance_past_gap<'a, F>(&mut self, now: Instant, deliver: &mut F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        loop {
            if self.slots.is_empty() || self.buffered_count == 0 {
                self.gap_origin_ts = None;
                self.gap_opened_at = None;
                return;
            }
            let Some(mut cur) = self.expected_seq else { return };
            let mut target_seq = None;
            let mut max_cleared: Option<(u16, u32)> = None;
            let gap_ts = self.gap_origin_ts;
            for _ in 0..REORDER_WINDOW {
                let idx = (cur as usize) & (REORDER_WINDOW - 1);
                if let Some(pkt) = &self.slots[idx] {
                    if pkt.header.sequence == cur {
                        if gap_ts.map(|gts| pkt.header.timestamp != gts).unwrap_or(true) {
                            target_seq = Some((cur, pkt.header.timestamp));
                            break;
                        }
                        max_cleared = Some((cur, pkt.header.timestamp));
                        self.slots[idx] = None;
                        self.buffered_count = self.buffered_count.saturating_sub(1);
                    }
                }
                cur = cur.wrapping_add(1);
            }

            if let Some((next_seq, next_ts)) = target_seq {
                deliver(OrderedItem::Gap(next_ts));
                self.expected_seq = Some(next_seq);
                self.drain_ready(deliver);
                self.refresh_gap_origin(now, deliver);
                if let Some(new_gap_ts) = self.gap_origin_ts {
                    if self.has_newer_completed_frame(new_gap_ts) {
                        continue;
                    }
                }
                return;
            } else {
                let fallback_ts = max_cleared
                    .map(|(_, ts)| ts)
                    .or(gap_ts)
                    .or(self.last_in_order_ts)
                    .unwrap_or(0);
                if let Some((last_seq, ts)) = max_cleared {
                    self.expected_seq = Some(last_seq.wrapping_add(1));
                    self.last_in_order_ts = Some(ts);
                }
                self.last_in_order_marker = true;
                self.clear_all();
                deliver(OrderedItem::Gap(fallback_ts));
                return;
            }
        }
    }

    fn force_jump_to<'a, F>(&mut self, header: RtpHeader, payload: &'a [u8], deliver: &mut F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        self.clear_all();
        deliver(OrderedItem::Gap(header.timestamp));
        self.expected_seq = Some(header.sequence.wrapping_add(1));
        self.last_in_order_ts = Some(header.timestamp);
        self.last_in_order_marker = header.marker;
        deliver(OrderedItem::Borrowed(header, payload));
    }

    fn refresh_gap_origin<'a, F>(&mut self, now: Instant, deliver: &mut F)
    where
        F: FnMut(OrderedItem<'a>),
    {
        if self.buffered_count == 0 || self.slots.is_empty() {
            self.gap_origin_ts = None;
            self.gap_opened_at = None;
            return;
        }
        let Some(mut cur) = self.expected_seq else { return };
        for _ in 0..REORDER_WINDOW {
            let idx = (cur as usize) & (REORDER_WINDOW - 1);
            if let Some(pkt) = &self.slots[idx] {
                if pkt.header.sequence == cur {
                    let origin_ts = if self.last_in_order_marker {
                        pkt.header.timestamp
                    } else {
                        self.last_in_order_ts.unwrap_or(pkt.header.timestamp)
                    };
                    self.gap_origin_ts = Some(origin_ts);
                    self.gap_opened_at = Some(now);
                    deliver(OrderedItem::Event(ReorderEvent::GapOpened));
                    return;
                }
            }
            cur = cur.wrapping_add(1);
        }
        self.gap_origin_ts = None;
        self.gap_opened_at = None;
    }

    fn clear_all(&mut self) {
        if !self.slots.is_empty() {
            self.slots.fill(None);
        }
        self.buffered_count = 0;
        self.gap_origin_ts = None;
        self.gap_opened_at = None;
    }
}

#[derive(Debug, Default)]
pub struct H264Assembler {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub params_generation: u64,
    pub loss_drops: u64,
    reorder: ReorderQueue,
    reorder_stats: ReorderStats,
    current_buf: Vec<u8>,
    nal_count: usize,
    current_ts: Option<u32>,
    fu_offset: Option<(usize, u8)>,
    frame_has_slice: bool,
    frame_is_key: bool,
    ready: VecDeque<AccessUnit>,
}

impl H264Assembler {
    pub fn new() -> Self {
        Self {
            current_buf: Vec::with_capacity(65536),
            ..Self::default()
        }
    }

    pub fn push(&mut self, header: &RtpHeader, payload: &[u8]) -> Option<AccessUnit> {
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.push(*header, payload, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn drain_extra(&mut self) -> Option<AccessUnit> {
        self.ready.pop_front()
    }

    #[inline]
    pub fn stall_deadline(&self) -> Option<Instant> {
        self.reorder.stall_deadline()
    }

    pub fn flush_stalled(&mut self, now: Instant) -> Option<AccessUnit> {
        if self.reorder.stall_deadline().is_none() {
            return self.ready.pop_front();
        }
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.flush_if_stalled(now, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn reorder_stats(&self) -> ReorderStats {
        self.reorder_stats
    }

    fn on_gap(&mut self, next_ts: u32) {
        self.loss_drops = self.loss_drops.saturating_add(1);
        self.current_buf.clear();
        self.nal_count = 0;
        self.fu_offset = None;
        self.frame_has_slice = false;
        self.frame_is_key = false;
        self.current_ts = Some(next_ts);
    }

    fn cancel_open_fu(&mut self) {
        if let Some((off, _)) = self.fu_offset.take() {
            self.current_buf.truncate(off);
        }
    }

    fn process_ordered(&mut self, header: &RtpHeader, payload: &[u8]) {
        if let Some(ts) = self.current_ts {
            if ts != header.timestamp {
                self.cancel_open_fu();
                if self.frame_has_slice {
                    if let Some(au) = self.flush(header.timestamp) {
                        self.ready.push_back(au);
                    }
                } else {
                    self.current_buf.clear();
                    self.nal_count = 0;
                    self.frame_is_key = false;
                    self.current_ts = Some(header.timestamp);
                }
            }
        } else {
            self.current_ts = Some(header.timestamp);
        }

        if !payload.is_empty() {
            let nal_type = payload[0] & 0x1F;
            match nal_type {
                1..=23 => {
                    self.cancel_open_fu();
                    self.push_nal_slice(payload);
                }
                24 => {
                    self.cancel_open_fu();
                    let mut rest = &payload[1..];
                    while rest.len() >= 2 {
                        let size = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                        rest = &rest[2..];
                        if rest.len() < size {
                            break;
                        }
                        self.push_nal_slice(&rest[..size]);
                        rest = &rest[size..];
                    }
                }
                28 if payload.len() >= 2 => {
                    let indicator = payload[0];
                    let fu_header = payload[1];
                    let start = (fu_header & 0x80) != 0;
                    let end = (fu_header & 0x40) != 0;
                    let real_type = fu_header & 0x1F;
                    let real_header = (indicator & 0xE0) | real_type;
                    if start {
                        self.cancel_open_fu();
                        let off = self.current_buf.len();
                        self.current_buf.extend_from_slice(&[0, 0, 0, 0, real_header]);
                        self.current_buf.extend_from_slice(&payload[2..]);
                        self.fu_offset = Some((off, real_type));
                    } else if let Some((_, expected_ty)) = self.fu_offset {
                        if expected_ty == real_type {
                            self.current_buf.extend_from_slice(&payload[2..]);
                        } else {
                            self.cancel_open_fu();
                        }
                    }
                    if end {
                        if let Some((off, ty)) = self.fu_offset.take() {
                            let nal_len = self.current_buf.len() - off - 4;
                            match ty {
                                7 => {
                                    let sps_bytes = self.current_buf[off + 4..].to_vec();
                                    self.current_buf.truncate(off);
                                    self.update_sps(&sps_bytes);
                                }
                                8 => {
                                    let pps_bytes = self.current_buf[off + 4..].to_vec();
                                    self.current_buf.truncate(off);
                                    self.update_pps(&pps_bytes);
                                }
                                1 | 5 | 6 | 9 => {
                                    self.current_buf[off..off + 4]
                                        .copy_from_slice(&(nal_len as u32).to_be_bytes());
                                    self.nal_count += 1;
                                    if ty == 1 || ty == 5 {
                                        self.frame_has_slice = true;
                                    }
                                    if ty == 5 {
                                        self.frame_is_key = true;
                                    }
                                }
                                _ => {
                                    self.current_buf.truncate(off);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if header.marker {
            self.cancel_open_fu();
            if let Some(au) = self.flush(header.timestamp) {
                self.ready.push_back(au);
            }
        }
    }

    fn update_sps(&mut self, nal: &[u8]) {
        if self.sps.as_deref() != Some(nal) {
            self.sps = Some(nal.to_vec());
            self.params_generation = self.params_generation.wrapping_add(1);
        }
    }

    fn update_pps(&mut self, nal: &[u8]) {
        if self.pps.as_deref() != Some(nal) {
            self.pps = Some(nal.to_vec());
            self.params_generation = self.params_generation.wrapping_add(1);
        }
    }

    fn push_nal_slice(&mut self, nal: &[u8]) {
        if nal.is_empty() {
            return;
        }
        let ty = nal[0] & 0x1F;
        match ty {
            7 => self.update_sps(nal),
            8 => self.update_pps(nal),
            1 | 5 | 6 | 9 => {
                self.current_buf.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                self.current_buf.extend_from_slice(nal);
                self.nal_count += 1;
                if ty == 1 || ty == 5 {
                    self.frame_has_slice = true;
                }
                if ty == 5 {
                    self.frame_is_key = true;
                }
            }
            _ => {}
        }
    }

    fn flush(&mut self, next_ts: u32) -> Option<AccessUnit> {
        let ts = self.current_ts.unwrap_or(0);
        self.current_ts = Some(next_ts);
        let is_key = self.frame_is_key;
        let nal_count = self.nal_count;
        self.frame_has_slice = false;
        self.frame_is_key = false;
        self.nal_count = 0;
        if self.current_buf.is_empty() || nal_count == 0 {
            self.current_buf.clear();
            return None;
        }
        let cap = self.current_buf.len().clamp(16384, 262_144);
        let data = std::mem::replace(&mut self.current_buf, Vec::with_capacity(cap));
        Some(AccessUnit { data, nal_count, timestamp: ts, is_keyframe: is_key })
    }
}

#[derive(Debug, Default)]
pub struct HevcAssembler {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub params_generation: u64,
    pub loss_drops: u64,
    reorder: ReorderQueue,
    reorder_stats: ReorderStats,
    current_buf: Vec<u8>,
    nal_count: usize,
    current_ts: Option<u32>,
    fu_offset: Option<(usize, u8)>,
    frame_has_slice: bool,
    frame_is_key: bool,
    ready: VecDeque<AccessUnit>,
}

fn hevc_nal_type(nal: &[u8]) -> u8 {
    if nal.len() >= 2 {
        (nal[0] >> 1) & 0x3F
    } else {
        0
    }
}

impl HevcAssembler {
    pub fn new() -> Self {
        Self {
            current_buf: Vec::with_capacity(65536),
            ..Self::default()
        }
    }

    pub fn push(&mut self, header: &RtpHeader, payload: &[u8]) -> Option<AccessUnit> {
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.push(*header, payload, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn drain_extra(&mut self) -> Option<AccessUnit> {
        self.ready.pop_front()
    }

    #[inline]
    pub fn stall_deadline(&self) -> Option<Instant> {
        self.reorder.stall_deadline()
    }

    pub fn flush_stalled(&mut self, now: Instant) -> Option<AccessUnit> {
        if self.reorder.stall_deadline().is_none() {
            return self.ready.pop_front();
        }
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.flush_if_stalled(now, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn reorder_stats(&self) -> ReorderStats {
        self.reorder_stats
    }

    fn on_gap(&mut self, next_ts: u32) {
        self.loss_drops = self.loss_drops.saturating_add(1);
        self.current_buf.clear();
        self.nal_count = 0;
        self.fu_offset = None;
        self.frame_has_slice = false;
        self.frame_is_key = false;
        self.current_ts = Some(next_ts);
    }

    fn cancel_open_fu(&mut self) {
        if let Some((off, _)) = self.fu_offset.take() {
            self.current_buf.truncate(off);
        }
    }

    fn process_ordered(&mut self, header: &RtpHeader, payload: &[u8]) {
        if let Some(ts) = self.current_ts {
            if ts != header.timestamp {
                self.cancel_open_fu();
                if self.frame_has_slice {
                    if let Some(au) = self.flush(header.timestamp) {
                        self.ready.push_back(au);
                    }
                } else {
                    self.current_buf.clear();
                    self.nal_count = 0;
                    self.frame_is_key = false;
                    self.current_ts = Some(header.timestamp);
                }
            }
        } else {
            self.current_ts = Some(header.timestamp);
        }

        if payload.len() >= 2 {
            let ty = hevc_nal_type(payload);
            match ty {
                48 => {
                    self.cancel_open_fu();
                    let mut rest = &payload[2..];
                    while rest.len() >= 2 {
                        let size = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                        rest = &rest[2..];
                        if rest.len() < size {
                            break;
                        }
                        self.push_nal_slice(&rest[..size]);
                        rest = &rest[size..];
                    }
                }
                49 => {
                    if payload.len() >= 3 {
                        let fu = payload[2];
                        let start = (fu & 0x80) != 0;
                        let end = (fu & 0x40) != 0;
                        let real_type = fu & 0x3F;
                        if start {
                            self.cancel_open_fu();
                            let off = self.current_buf.len();
                            let hdr0 = ((real_type << 1) & 0x7E) | (payload[0] & 0x81);
                            let hdr1 = payload[1];
                            self.current_buf.extend_from_slice(&[0, 0, 0, 0, hdr0, hdr1]);
                            self.current_buf.extend_from_slice(&payload[3..]);
                            self.fu_offset = Some((off, real_type));
                        } else if let Some((_, expected_ty)) = self.fu_offset {
                            if expected_ty == real_type {
                                self.current_buf.extend_from_slice(&payload[3..]);
                            } else {
                                self.cancel_open_fu();
                            }
                        }
                        if end {
                            if let Some((off, real_ty)) = self.fu_offset.take() {
                                let nal_len = self.current_buf.len() - off - 4;
                                match real_ty {
                                    32 => {
                                        let v = self.current_buf[off + 4..].to_vec();
                                        self.current_buf.truncate(off);
                                        self.update_vps(&v);
                                    }
                                    33 => {
                                        let v = self.current_buf[off + 4..].to_vec();
                                        self.current_buf.truncate(off);
                                        self.update_sps(&v);
                                    }
                                    34 => {
                                        let v = self.current_buf[off + 4..].to_vec();
                                        self.current_buf.truncate(off);
                                        self.update_pps(&v);
                                    }
                                    0..=21 | 35 | 39 | 40 => {
                                        self.current_buf[off..off + 4]
                                            .copy_from_slice(&(nal_len as u32).to_be_bytes());
                                        self.nal_count += 1;
                                        if matches!(real_ty, 0..=21) {
                                            self.frame_has_slice = true;
                                        }
                                        if matches!(real_ty, 16..=21) {
                                            self.frame_is_key = true;
                                        }
                                    }
                                    _ => {
                                        self.current_buf.truncate(off);
                                    }
                                }
                            }
                        }
                    }
                }
                50 => {}
                0..=47 => {
                    self.cancel_open_fu();
                    self.push_nal_slice(payload);
                }
                _ => {}
            }
        }

        if header.marker {
            self.cancel_open_fu();
            if let Some(au) = self.flush(header.timestamp) {
                self.ready.push_back(au);
            }
        }
    }

    fn update_vps(&mut self, nal: &[u8]) {
        if self.vps.as_deref() != Some(nal) {
            self.vps = Some(nal.to_vec());
            self.params_generation = self.params_generation.wrapping_add(1);
        }
    }

    fn update_sps(&mut self, nal: &[u8]) {
        if self.sps.as_deref() != Some(nal) {
            self.sps = Some(nal.to_vec());
            self.params_generation = self.params_generation.wrapping_add(1);
        }
    }

    fn update_pps(&mut self, nal: &[u8]) {
        if self.pps.as_deref() != Some(nal) {
            self.pps = Some(nal.to_vec());
            self.params_generation = self.params_generation.wrapping_add(1);
        }
    }

    fn push_nal_slice(&mut self, nal: &[u8]) {
        if nal.len() < 2 {
            return;
        }
        let ty = hevc_nal_type(nal);
        match ty {
            32 => self.update_vps(nal),
            33 => self.update_sps(nal),
            34 => self.update_pps(nal),
            0..=21 | 35 | 39 | 40 => {
                self.current_buf.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                self.current_buf.extend_from_slice(nal);
                self.nal_count += 1;
                if matches!(ty, 0..=21) {
                    self.frame_has_slice = true;
                }
                if matches!(ty, 16..=21) {
                    self.frame_is_key = true;
                }
            }
            _ => {}
        }
    }

    fn flush(&mut self, next_ts: u32) -> Option<AccessUnit> {
        let ts = self.current_ts.unwrap_or(0);
        self.current_ts = Some(next_ts);
        let is_key = self.frame_is_key;
        let nal_count = self.nal_count;
        self.frame_has_slice = false;
        self.frame_is_key = false;
        self.nal_count = 0;
        if self.current_buf.is_empty() || nal_count == 0 {
            self.current_buf.clear();
            return None;
        }
        let cap = self.current_buf.len().clamp(16384, 262_144);
        let data = std::mem::replace(&mut self.current_buf, Vec::with_capacity(cap));
        Some(AccessUnit { data, nal_count, timestamp: ts, is_keyframe: is_key })
    }
}

pub fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value: usize = 0;
    let mut shift = 0u32;
    for (i, &b) in data.iter().enumerate() {
        if i >= 8 {
            return None;
        }
        value |= ((b & 0x7F) as usize) << shift;
        if (b & 0x80) == 0 {
            return Some((value, i + 1));
        }
        shift += 7;
    }
    None
}

pub fn write_leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some((self.data[byte_idx] >> bit_idx) & 1)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | (self.read_bit()? as u32);
        }
        Some(v)
    }

    fn read_uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        loop {
            let b = self.read_bit()?;
            if b == 1 {
                break;
            }
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let val = self.read_bits(leading_zeros)?;
        Some(val + (1u32 << leading_zeros) - 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av1SeqInfo {
    pub seq_profile: u8,
    pub seq_level_idx_0: u8,
    pub seq_tier_0: u8,
    pub high_bitdepth: u8,
    pub twelve_bit: u8,
    pub monochrome: u8,
    pub subsampling_x: u8,
    pub subsampling_y: u8,
    pub chroma_sample_position: u8,
    pub width: u32,
    pub height: u32,
}

impl Default for Av1SeqInfo {
    fn default() -> Self {
        Self {
            seq_profile: 0,
            seq_level_idx_0: 8,
            seq_tier_0: 0,
            high_bitdepth: 0,
            twelve_bit: 0,
            monochrome: 0,
            subsampling_x: 1,
            subsampling_y: 1,
            chroma_sample_position: 0,
            width: 1920,
            height: 1080,
        }
    }
}

pub fn parse_av1_sequence_header_payload(payload: &[u8]) -> Option<Av1SeqInfo> {
    let mut br = BitReader::new(payload);
    let seq_profile = br.read_bits(3)? as u8;
    let _still_picture = br.read_bit()?;
    let reduced_still_picture_header = br.read_bit()?;

    let mut seq_level_idx_0 = 0u8;
    let mut seq_tier_0 = 0u8;

    if reduced_still_picture_header == 1 {
        seq_level_idx_0 = br.read_bits(5)? as u8;
    } else {
        let timing_info_present = br.read_bit()?;
        let mut decoder_model_info_present = 0u8;
        let mut buffer_delay_length_minus_1 = 0usize;
        if timing_info_present == 1 {
            let _num_units_in_display_tick = br.read_bits(32)?;
            let _time_scale = br.read_bits(32)?;
            let equal_picture_interval = br.read_bit()?;
            if equal_picture_interval == 1 {
                let _ = br.read_uvlc()?;
            }
            decoder_model_info_present = br.read_bit()?;
            if decoder_model_info_present == 1 {
                buffer_delay_length_minus_1 = br.read_bits(5)? as usize;
                let _num_units_in_decoding_tick = br.read_bits(32)?;
                let _buffer_removal_time_length_minus_1 = br.read_bits(5)?;
                let _frame_presentation_time_length_minus_1 = br.read_bits(5)?;
            }
        }
        let initial_display_delay_present = br.read_bit()?;
        let operating_points_cnt_minus_1 = br.read_bits(5)? as usize;
        for op in 0..=operating_points_cnt_minus_1 {
            let _operating_point_idc = br.read_bits(12)?;
            let level = br.read_bits(5)? as u8;
            let tier = if level > 7 { br.read_bit()? } else { 0 };
            if op == 0 {
                seq_level_idx_0 = level;
                seq_tier_0 = tier;
            }
            if decoder_model_info_present == 1 {
                let decoder_model_present_for_this_op = br.read_bit()?;
                if decoder_model_present_for_this_op == 1 {
                    let n = buffer_delay_length_minus_1 + 1;
                    let _decoder_buffer_delay = br.read_bits(n)?;
                    let _encoder_buffer_delay = br.read_bits(n)?;
                    let _low_delay_mode_flag = br.read_bit()?;
                }
            }
            if initial_display_delay_present == 1 {
                let idd_present = br.read_bit()?;
                if idd_present == 1 {
                    let _idd_minus_1 = br.read_bits(4)?;
                }
            }
        }
    }

    let frame_width_bits_minus_1 = br.read_bits(4)? as usize;
    let frame_height_bits_minus_1 = br.read_bits(4)? as usize;
    let width = br.read_bits(frame_width_bits_minus_1 + 1)? + 1;
    let height = br.read_bits(frame_height_bits_minus_1 + 1)? + 1;

    if reduced_still_picture_header == 0 {
        let frame_id_numbers_present = br.read_bit()?;
        if frame_id_numbers_present == 1 {
            let _delta_frame_id_length_minus_2 = br.read_bits(4)?;
            let _additional_frame_id_length_minus_1 = br.read_bits(3)?;
        }
    }

    let _use_128x128_superblock = br.read_bit()?;
    let _enable_filter_intra = br.read_bit()?;
    let _enable_intra_edge_filter = br.read_bit()?;

    if reduced_still_picture_header == 0 {
        let _enable_interintra_compound = br.read_bit()?;
        let _enable_masked_compound = br.read_bit()?;
        let _enable_warped_motion = br.read_bit()?;
        let _enable_dual_filter = br.read_bit()?;
        let enable_order_hint = br.read_bit()?;
        if enable_order_hint == 1 {
            let _enable_jnt_comp = br.read_bit()?;
            let _enable_ref_frame_mvs = br.read_bit()?;
        }
        let seq_choose_screen_content_tools = br.read_bit()?;
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools == 1 {
            2
        } else {
            br.read_bit()?
        };
        if seq_force_screen_content_tools > 0 {
            let seq_choose_integer_mv = br.read_bit()?;
            if seq_choose_integer_mv == 0 {
                let _seq_force_integer_mv = br.read_bit()?;
            }
        }
        if enable_order_hint == 1 {
            let _order_hint_bits_minus_1 = br.read_bits(3)?;
        }
    }

    let _enable_superres = br.read_bit()?;
    let _enable_cdef = br.read_bit()?;
    let _enable_restoration = br.read_bit()?;

    let high_bitdepth = br.read_bit()?;
    let twelve_bit = if seq_profile == 2 && high_bitdepth == 1 { br.read_bit()? } else { 0 };
    let monochrome = if seq_profile == 1 { 0 } else { br.read_bit()? };
    let color_description_present = br.read_bit()?;
    let mut color_primaries = 2u32;
    let mut transfer_characteristics = 2u32;
    let mut matrix_coefficients = 2u32;
    if color_description_present == 1 {
        color_primaries = br.read_bits(8)?;
        transfer_characteristics = br.read_bits(8)?;
        matrix_coefficients = br.read_bits(8)?;
    }

    let (subsampling_x, subsampling_y, chroma_sample_position) = if monochrome == 1 {
        let _color_range = br.read_bit()?;
        (1u8, 1u8, 0u8)
    } else if color_primaries == 1 && transfer_characteristics == 13 && matrix_coefficients == 0 {
        (0u8, 0u8, 0u8)
    } else {
        let _color_range = br.read_bit()?;
        let (sx, sy) = match seq_profile {
            0 => (1u8, 1u8),
            1 => (0u8, 0u8),
            _ => {
                if twelve_bit == 1 {
                    let sx = br.read_bit()?;
                    let sy = if sx == 1 { br.read_bit()? } else { 0 };
                    (sx, sy)
                } else {
                    (1u8, 0u8)
                }
            }
        };
        let csp = if sx == 1 && sy == 1 { br.read_bits(2).unwrap_or(0) as u8 } else { 0 };
        (sx, sy, csp)
    };

    Some(Av1SeqInfo {
        seq_profile,
        seq_level_idx_0,
        seq_tier_0,
        high_bitdepth,
        twelve_bit,
        monochrome,
        subsampling_x,
        subsampling_y,
        chroma_sample_position,
        width,
        height,
    })
}

pub fn split_obu_header_and_payload(raw_obu: &[u8]) -> Option<(&[u8], &[u8], u8)> {
    if raw_obu.is_empty() {
        return None;
    }
    let b0 = raw_obu[0];
    let obu_type = (b0 >> 3) & 0x0F;
    let has_ext = (b0 & 0x04) != 0;
    let has_size = (b0 & 0x02) != 0;
    let hdr_len = if has_ext { 2 } else { 1 };
    if raw_obu.len() < hdr_len {
        return None;
    }
    let header_slice = &raw_obu[..hdr_len];
    let after_hdr = &raw_obu[hdr_len..];
    if has_size {
        let (sz, consumed) = read_leb128(after_hdr)?;
        let end = consumed.checked_add(sz)?;
        if after_hdr.len() < end {
            return None;
        }
        Some((header_slice, &after_hdr[consumed..end], obu_type))
    } else {
        Some((header_slice, after_hdr, obu_type))
    }
}

pub fn encode_obu_with_size(header_slice: &[u8], payload: &[u8], out: &mut Vec<u8>) {
    if header_slice.is_empty() {
        return;
    }
    out.push((header_slice[0] | 0x02) & 0x7F);
    if header_slice.len() > 1 {
        out.push(header_slice[1]);
    }
    write_leb128(payload.len(), out);
    out.extend_from_slice(payload);
}

pub fn build_av1c_record(sequence_header_obu: &[u8]) -> Option<(Vec<u8>, Av1SeqInfo)> {
    let (hdr, payload, obu_type) = split_obu_header_and_payload(sequence_header_obu)?;
    if obu_type != 1 || payload.is_empty() {
        return None;
    }
    let info = parse_av1_sequence_header_payload(payload).unwrap_or_default();
    let mut canonical_obu = Vec::with_capacity(hdr.len() + 4 + payload.len());
    encode_obu_with_size(hdr, payload, &mut canonical_obu);

    let mut record = Vec::with_capacity(4 + canonical_obu.len());
    record.push(0x81);
    record.push(((info.seq_profile & 0x07) << 5) | (info.seq_level_idx_0 & 0x1F));
    record.push(
        ((info.seq_tier_0 & 1) << 7)
            | ((info.high_bitdepth & 1) << 6)
            | ((info.twelve_bit & 1) << 5)
            | ((info.monochrome & 1) << 4)
            | ((info.subsampling_x & 1) << 3)
            | ((info.subsampling_y & 1) << 2)
            | (info.chroma_sample_position & 0x03),
    );
    record.push(0x00);
    record.extend_from_slice(&canonical_obu);
    Some((record, info))
}

#[derive(Debug, Clone)]
pub struct Av1AccessUnit {
    pub obu_count: usize,
    pub stream: Vec<u8>,
    pub timestamp: u32,
    pub is_keyframe: bool,
}

#[derive(Debug, Default)]
pub struct Av1Assembler {
    pub sequence_header: Option<Vec<u8>>,
    pub params_generation: u64,
    pub loss_drops: u64,
    reorder: ReorderQueue,
    reorder_stats: ReorderStats,
    obu_count: usize,
    current_stream: Vec<u8>,
    current_ts: Option<u32>,
    pending_fragment: Option<Vec<u8>>,
    frame_started: bool,
    frame_is_key: bool,
    ready: VecDeque<Av1AccessUnit>,
}

impl Av1Assembler {
    pub fn new() -> Self {
        Self {
            current_stream: Vec::with_capacity(65536),
            ..Self::default()
        }
    }

    pub fn push(&mut self, header: &RtpHeader, payload: &[u8]) -> Option<Av1AccessUnit> {
        if payload.is_empty() {
            return None;
        }
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.push(*header, payload, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn drain_extra(&mut self) -> Option<Av1AccessUnit> {
        self.ready.pop_front()
    }

    #[inline]
    pub fn stall_deadline(&self) -> Option<Instant> {
        self.reorder.stall_deadline()
    }

    pub fn flush_stalled(&mut self, now: Instant) -> Option<Av1AccessUnit> {
        if self.reorder.stall_deadline().is_none() {
            return self.ready.pop_front();
        }
        let mut reorder = std::mem::take(&mut self.reorder);
        reorder.flush_if_stalled(now, |item| match item {
            OrderedItem::Borrowed(h, p) => self.process_ordered(&h, p),
            OrderedItem::Owned(pkt) => self.process_ordered(&pkt.header, &pkt.payload),
            OrderedItem::Gap(next_ts) => self.on_gap(next_ts),
            OrderedItem::Event(event) => self.reorder_stats.record(event),
        });
        self.reorder = reorder;
        self.ready.pop_front()
    }

    pub fn reorder_stats(&self) -> ReorderStats {
        self.reorder_stats
    }

    fn on_gap(&mut self, next_ts: u32) {
        self.loss_drops = self.loss_drops.saturating_add(1);
        self.obu_count = 0;
        self.current_stream.clear();
        self.pending_fragment = None;
        self.frame_started = false;
        self.frame_is_key = false;
        self.current_ts = Some(next_ts);
    }

    fn process_ordered(&mut self, header: &RtpHeader, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        if let Some(ts) = self.current_ts {
            if ts != header.timestamp {
                if self.frame_started {
                    if let Some(done) = self.take_frame(header.timestamp) {
                        self.ready.push_back(done);
                    }
                } else {
                    self.current_ts = Some(header.timestamp);
                }
            }
        }
        self.ingest(header, payload);
        if header.marker {
            if let Some(done) = self.take_frame(header.timestamp) {
                self.ready.push_back(done);
            }
        }
    }

    fn take_frame(&mut self, next_ts: u32) -> Option<Av1AccessUnit> {
        let ts = self.current_ts.unwrap_or(0);
        self.current_ts = Some(next_ts);
        self.frame_started = false;
        let is_key = self.frame_is_key;
        self.frame_is_key = false;
        let obu_count = self.obu_count;
        self.obu_count = 0;
        if obu_count == 0 || self.current_stream.is_empty() {
            self.current_stream.clear();
            None
        } else {
            let cap = self.current_stream.len().clamp(16384, 262_144);
            let stream = std::mem::replace(&mut self.current_stream, Vec::with_capacity(cap));
            Some(Av1AccessUnit { obu_count, stream, timestamp: ts, is_keyframe: is_key })
        }
    }

    fn ingest<'a>(&mut self, header: &RtpHeader, payload: &'a [u8]) {
        if self.current_ts.is_none() {
            self.current_ts = Some(header.timestamp);
        }
        self.frame_started = true;

        let agg = payload[0];
        let z = (agg & 0x80) != 0;
        let y = (agg & 0x40) != 0;
        let w = ((agg >> 4) & 0x03) as usize;
        let n = (agg & 0x08) != 0;

        if n {
            self.pending_fragment = None;
            self.frame_is_key = true;
        } else if !z {
            self.pending_fragment = None;
        }

        let mut rest = &payload[1..];
        let mut stack_elems: [&[u8]; 8] = [&[]; 8];
        let mut stack_len = 0usize;
        let mut heap_elems: Vec<&[u8]> = Vec::new();
        let mut push_elem = |slice: &'a [u8]| {
            if heap_elems.is_empty() && stack_len < stack_elems.len() {
                stack_elems[stack_len] = slice;
                stack_len += 1;
            } else {
                if heap_elems.is_empty() {
                    heap_elems.reserve(stack_len + 4);
                    heap_elems.extend_from_slice(&stack_elems[..stack_len]);
                }
                heap_elems.push(slice);
            }
        };

        if w == 0 {
            while !rest.is_empty() {
                if let Some((sz, consumed)) = read_leb128(rest) {
                    let after = &rest[consumed..];
                    if after.len() >= sz {
                        push_elem(&after[..sz]);
                        rest = &after[sz..];
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else {
            for idx in 0..w {
                if idx + 1 < w {
                    let Some((sz, consumed)) = read_leb128(rest) else { return };
                    let after = &rest[consumed..];
                    if after.len() < sz {
                        return;
                    }
                    push_elem(&after[..sz]);
                    rest = &after[sz..];
                } else {
                    push_elem(rest);
                    rest = &[];
                }
            }
        }

        let elems: &[&[u8]] = if heap_elems.is_empty() {
            &stack_elems[..stack_len]
        } else {
            &heap_elems
        };
        let count = elems.len();
        if count == 0 {
            return;
        }

        for (idx, &elem) in elems.iter().enumerate() {
            let is_first = idx == 0;
            let is_last = idx + 1 == count;

            if is_first && z {
                let Some(mut frag) = self.pending_fragment.take() else {
                    continue;
                };
                frag.extend_from_slice(elem);
                if is_last && y {
                    self.pending_fragment = Some(frag);
                } else {
                    self.store_obu(&frag);
                }
            } else if is_last && y {
                let mut frag = Vec::with_capacity(elem.len() * 2);
                frag.extend_from_slice(elem);
                self.pending_fragment = Some(frag);
            } else {
                self.store_obu(elem);
            }
        }
    }

    fn store_obu(&mut self, raw_obu: &[u8]) {
        let Some((hdr, payload, obu_type)) = split_obu_header_and_payload(raw_obu) else {
            return;
        };
        if obu_type == 2 || obu_type == 15 {
            return;
        }
        let start = self.current_stream.len();
        encode_obu_with_size(hdr, payload, &mut self.current_stream);

        if obu_type == 1 {
            let encoded = &self.current_stream[start..];
            if self.sequence_header.as_deref() != Some(encoded) {
                self.sequence_header = Some(encoded.to_vec());
                self.params_generation = self.params_generation.wrapping_add(1);
            }
            self.frame_is_key = true;
        } else if (obu_type == 3 || obu_type == 6) && !payload.is_empty() {
            let show_existing = (payload[0] & 0x80) != 0;
            if !show_existing {
                let frame_type = (payload[0] >> 5) & 0x03;
                if frame_type == 0 {
                    self.frame_is_key = true;
                }
            }
        }
        self.obu_count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(marker: bool, ts: u32, seq: u16) -> RtpHeader {
        RtpHeader { payload_type: 96, sequence: seq, timestamp: ts, marker, payload_offset: 12 }
    }

    #[test]
    fn h264_fu_a_reassembly_zero_extra_alloc() {
        let mut a = H264Assembler::new();
        let nal = {
            let mut v = vec![0x65u8];
            v.extend((0..100u16).map(|i| i as u8));
            v
        };
        let _ = a.push(&hdr(false, 1000, 1), &[0x67, 0x64, 0x00]);
        assert_eq!(a.params_generation, 1);
        let _ = a.push(&hdr(false, 1000, 2), &[0x67, 0x64, 0x00]);
        assert_eq!(a.params_generation, 1);

        let start = {
            let mut v = vec![0x7C, 0x85];
            v.extend(&nal[1..40]);
            v
        };
        let _ = a.push(&hdr(false, 1000, 3), &start);
        let mid = {
            let mut v = vec![0x7C, 0x05];
            v.extend(&nal[40..90]);
            v
        };
        let _ = a.push(&hdr(false, 1000, 4), &mid);
        let end = {
            let mut v = vec![0x7C, 0x45];
            v.extend(&nal[90..]);
            v
        };
        let au = a.push(&hdr(true, 1000, 5), &end).expect("access unit");
        assert!(au.is_keyframe);
        assert_eq!(au.nal_count, 1);
        let sample = au.sample_data();
        assert_eq!(&sample[..4], &(nal.len() as u32).to_be_bytes());
        assert_eq!(&sample[4..], &nal[..]);
    }

    #[test]
    fn h264_reordered_packets_recovered_without_loss() {
        let mut a = H264Assembler::new();
        let nal = {
            let mut v = vec![0x65u8];
            v.extend((0..60u8).collect::<Vec<_>>());
            v
        };
        let p1 = {
            let mut v = vec![0x7C, 0x85];
            v.extend(&nal[1..20]);
            v
        };
        let p2 = {
            let mut v = vec![0x7C, 0x05];
            v.extend(&nal[20..40]);
            v
        };
        let p3 = {
            let mut v = vec![0x7C, 0x45];
            v.extend(&nal[40..]);
            v
        };

        assert!(a.push(&hdr(false, 1000, 10), &p1).is_none());
        assert!(a.push(&hdr(true, 1000, 12), &p3).is_none());
        assert_eq!(a.loss_drops, 0);
        let au = a.push(&hdr(false, 1000, 11), &p2).expect("recovered frame");
        assert_eq!(a.loss_drops, 0);
        assert!(au.is_keyframe);
        assert_eq!(&au.sample_data()[4..], &nal[..]);
    }

    #[test]
    fn h264_unrecovered_gap_flushes_when_next_frame_completes() {
        let mut a = H264Assembler::new();
        let _ = a.push(&hdr(false, 1000, 1), &[0x67, 0x64, 0x00]);
        let _ = a.push(&hdr(false, 2000, 2), &[0x41, 0x99]);
        let f_next = vec![0x65u8, 0x88, 0x84];
        let out = a.push(&hdr(true, 3000, 4), &f_next);
        assert_eq!(a.loss_drops, 1);
        let au = out.expect("next frame emitted");
        assert!(au.is_keyframe);
        assert_eq!(au.timestamp, 3000);
    }

    #[test]
    fn h264_stap_a() {
        let mut a = H264Assembler::new();
        let mut pkt = vec![0x78u8];
        pkt.extend(2u16.to_be_bytes());
        pkt.extend([0x67, 0x64]);
        pkt.extend(2u16.to_be_bytes());
        pkt.extend([0x68, 0xEE]);
        let _ = a.push(&hdr(false, 5, 1), &pkt);
        assert!(a.sps.is_some() && a.pps.is_some());
    }

    #[test]
    fn hevc_fu_reassembly_and_params() {
        let mut a = HevcAssembler::new();
        let nal = {
            let mut v = vec![0x26, 0x01];
            v.extend(vec![7u8; 50]);
            v
        };
        let _ = a.push(&hdr(false, 77, 1), &[0x40, 0x01, 0x01, 0x02]);
        assert!(a.vps.is_some());
        let start = {
            let mut v = vec![0x62, 0x01, 0x93];
            v.extend(&nal[2..20]);
            v
        };
        let _ = a.push(&hdr(false, 77, 2), &start);
        let end = {
            let mut v = vec![0x62, 0x01, 0x53];
            v.extend(&nal[20..]);
            v
        };
        let au = a.push(&hdr(true, 77, 3), &end).expect("au");
        assert_eq!(&au.sample_data()[4..], &nal[..]);
        assert!(au.is_keyframe);
    }

    #[test]
    fn av1_rtp_spec_w_and_fragmentation_and_av1c() {
        let mut a = Av1Assembler::new();
        let seq_payload = [0x08u8, 0x00, 0x00, 0x00, 0x43, 0xFF, 0xBC, 0x3F, 0x00, 0x80];
        let mut seq_obu = vec![0x08u8];
        seq_obu.extend_from_slice(&seq_payload);

        let mut pkt1 = vec![0x18u8];
        pkt1.extend_from_slice(&seq_obu);
        assert!(a.push(&hdr(false, 90, 1), &pkt1).is_none());

        let frame_obu_part1 = [0x30u8, 0x10, 0xAA, 0xBB];
        let frame_obu_part2 = [0xCCu8, 0xDD, 0xEE];

        let mut pkt2 = vec![0x50u8];
        pkt2.extend_from_slice(&frame_obu_part1);
        assert!(a.push(&hdr(false, 90, 2), &pkt2).is_none());

        let mut pkt3 = vec![0x90u8];
        pkt3.extend_from_slice(&frame_obu_part2);
        let au = a.push(&hdr(true, 90, 3), &pkt3).expect("av1 au");

        assert!(au.is_keyframe);
        assert!(a.sequence_header.is_some());
        assert_eq!(au.obu_count, 2);
        assert_eq!(au.stream[0] & 0x02, 0x02);

        let (av1c, _info) = build_av1c_record(a.sequence_header.as_ref().unwrap()).expect("av1c");
        assert_eq!(av1c[0], 0x81);
        assert_eq!(av1c[4] >> 3, 1);
    }

    #[test]
    fn h264_duplicate_and_late_packets_dropped() {
        let mut a = H264Assembler::new();
        let nal = vec![0x41u8, 0xAA, 0xBB];
        let _ = a.push(&hdr(false, 1000, 10), &nal);
        let _ = a.push(&hdr(false, 1000, 10), &nal);
        let _ = a.push(&hdr(false, 1000, 9), &nal);
        assert_eq!(a.loss_drops, 0);
        let out = a.push(&hdr(true, 1000, 11), &nal);
        assert!(out.is_some());
        assert_eq!(a.loss_drops, 0);
    }

    #[test]
    fn large_reordered_idr_recovers_within_64_window() {
        assert_eq!(REORDER_WINDOW, 64);
        let mut a = H264Assembler::new();
        let _ = a.push(&hdr(false, 1000, 1), &[0x67, 0x42, 0x00]);
        let _ = a.push(&hdr(false, 1000, 2), &[0x68, 0xCE]);
        let _ = a.push(&hdr(false, 1000, 3), &[0x7C, 0x85, 0x01, 0x02]);
        for seq in 5..64u16 {
            assert!(a.push(&hdr(false, 1000, seq), &[0x7C, 0x05, 0xAA, 0xBB]).is_none());
        }
        assert!(a.push(&hdr(true, 1000, 64), &[0x7C, 0x45, 0xCC]).is_none());
        assert_eq!(a.loss_drops, 0);
        let au = a.push(&hdr(false, 1000, 4), &[0x7C, 0x05, 0x03, 0x04]).expect("recovered large IDR");
        assert_eq!(a.loss_drops, 0);
        assert!(au.is_keyframe);
    }

    #[test]
    fn first_packet_reordered_heals_without_loss_across_codecs() {
        // H.264: T0 complete, then T1[1], T1[2, marker], T1[0]
        {
            let mut a = H264Assembler::new();
            let t0 = a.push(&hdr(true, 1000, 10), &[0x41, 0x10, 0x20]).expect("T0");
            assert_eq!(t0.timestamp, 1000);
            assert!(a.push(&hdr(false, 2000, 12), &[0x7C, 0x05, 0xBB]).is_none());
            assert!(a.push(&hdr(true, 2000, 13), &[0x7C, 0x45, 0xCC]).is_none());
            assert_eq!(a.loss_drops, 0);
            let t1 = a.push(&hdr(false, 2000, 11), &[0x7C, 0x85, 0xAA]).expect("T1 healed");
            assert_eq!(t1.timestamp, 2000);
            assert!(t1.is_keyframe);
            assert_eq!(&t1.sample_data()[4..], &[0x65, 0xAA, 0xBB, 0xCC]);
            assert_eq!(a.loss_drops, 0);
            assert_eq!(a.reorder_stats().gaps_healed, 1);
            assert!(a.stall_deadline().is_none());
        }

        // HEVC: T0 complete, then T1[1], T1[2, marker], T1[0]
        {
            let mut a = HevcAssembler::new();
            let t0 = a.push(&hdr(true, 1000, 10), &[0x02, 0x01, 0x11]).expect("T0");
            assert_eq!(t0.timestamp, 1000);
            assert!(a.push(&hdr(false, 2000, 12), &[0x62, 0x01, 0x13, 0xBB]).is_none());
            assert!(a.push(&hdr(true, 2000, 13), &[0x62, 0x01, 0x53, 0xCC]).is_none());
            assert_eq!(a.loss_drops, 0);
            let t1 = a.push(&hdr(false, 2000, 11), &[0x62, 0x01, 0x93, 0xAA]).expect("T1 healed");
            assert_eq!(t1.timestamp, 2000);
            assert!(t1.is_keyframe);
            assert_eq!(&t1.sample_data()[4..], &[0x26, 0x01, 0xAA, 0xBB, 0xCC]);
            assert_eq!(a.loss_drops, 0);
            assert_eq!(a.reorder_stats().gaps_healed, 1);
            assert!(a.stall_deadline().is_none());
        }

        // AV1: T0 complete, then T1[1], T1[2, marker], T1[0]
        {
            let mut a = Av1Assembler::new();
            let t0 = a.push(&hdr(true, 1000, 10), &[0x10, 0x30, 0x30, 0x01]).expect("T0");
            assert_eq!(t0.timestamp, 1000);
            assert!(a.push(&hdr(false, 2000, 12), &[0xD0, 0xBB]).is_none());
            assert!(a.push(&hdr(true, 2000, 13), &[0x90, 0xCC]).is_none());
            assert_eq!(a.loss_drops, 0);
            let t1 = a.push(&hdr(false, 2000, 11), &[0x58, 0x30, 0x10, 0xAA]).expect("T1 healed");
            assert_eq!(t1.timestamp, 2000);
            assert!(t1.is_keyframe);
            assert_eq!(a.loss_drops, 0);
            assert_eq!(a.reorder_stats().gaps_healed, 1);
            assert!(a.stall_deadline().is_none());
        }
    }

    #[test]
    fn back_to_back_gaps_deliver_intact_buffered_idr() {
        // H.264: T1 (missing mid-packet), T2 (missing marker), T3 (intact IDR), followed by T4
        {
            let mut a = H264Assembler::new();
            assert!(a.push(&hdr(false, 1000, 1), &[0x7C, 0x81, 0x10]).is_none());
            // seq 2 (T1 mid-packet) lost
            assert!(a.push(&hdr(true, 1000, 3), &[0x7C, 0x41, 0x20]).is_none());
            // T2 starts at seq 4, seq 5 (T2 marker) lost
            assert!(a.push(&hdr(false, 2000, 4), &[0x7C, 0x81, 0x30]).is_none());
            // T3 intact 2-packet IDR at seq 6..=7
            assert!(a.push(&hdr(false, 3000, 6), &[0x7C, 0x85, 0xAA]).is_none());
            let mut frames = Vec::new();
            if let Some(au) = a.push(&hdr(true, 3000, 7), &[0x7C, 0x45, 0xBB]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            if let Some(au) = a.push(&hdr(true, 4000, 8), &[0x41, 0xCC]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            let idr = frames.iter().find(|f| f.timestamp == 3000).expect("T3 IDR must be delivered intact");
            assert!(idr.is_keyframe);
            assert_eq!(&idr.sample_data()[4..], &[0x65, 0xAA, 0xBB]);
            assert!(frames.iter().any(|f| f.timestamp == 4000));
        }

        // HEVC: same back-to-back gap scenario
        {
            let mut a = HevcAssembler::new();
            assert!(a.push(&hdr(false, 1000, 1), &[0x62, 0x01, 0x81, 0x10]).is_none());
            assert!(a.push(&hdr(true, 1000, 3), &[0x62, 0x01, 0x41, 0x20]).is_none());
            assert!(a.push(&hdr(false, 2000, 4), &[0x62, 0x01, 0x81, 0x30]).is_none());
            assert!(a.push(&hdr(false, 3000, 6), &[0x62, 0x01, 0x93, 0xAA]).is_none());
            let mut frames = Vec::new();
            if let Some(au) = a.push(&hdr(true, 3000, 7), &[0x62, 0x01, 0x53, 0xBB]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            if let Some(au) = a.push(&hdr(true, 4000, 8), &[0x02, 0x01, 0xCC]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            let idr = frames.iter().find(|f| f.timestamp == 3000).expect("T3 HEVC IDR must be delivered intact");
            assert!(idr.is_keyframe);
            assert_eq!(&idr.sample_data()[4..], &[0x26, 0x01, 0xAA, 0xBB]);
            assert!(frames.iter().any(|f| f.timestamp == 4000));
        }

        // AV1: same back-to-back gap scenario
        {
            let mut a = Av1Assembler::new();
            assert!(a.push(&hdr(false, 1000, 1), &[0x50, 0x30, 0x30, 0x10]).is_none());
            assert!(a.push(&hdr(true, 1000, 3), &[0x90, 0x20]).is_none());
            assert!(a.push(&hdr(false, 2000, 4), &[0x50, 0x30, 0x30, 0x30]).is_none());
            assert!(a.push(&hdr(false, 3000, 6), &[0x58, 0x30, 0x10, 0xAA]).is_none());
            let mut frames = Vec::new();
            if let Some(au) = a.push(&hdr(true, 3000, 7), &[0x90, 0xBB]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            if let Some(au) = a.push(&hdr(true, 4000, 8), &[0x10, 0x30, 0x30, 0xCC]) {
                frames.push(au);
            }
            while let Some(au) = a.drain_extra() {
                frames.push(au);
            }
            let idr = frames.iter().find(|f| f.timestamp == 3000).expect("T3 AV1 keyframe must be delivered intact");
            assert!(idr.is_keyframe);
            assert!(frames.iter().any(|f| f.timestamp == 4000));
        }
    }

    #[test]
    fn stall_timeout_flushes_gap_on_static_screen_silence() {
        // H.264
        {
            let mut a = H264Assembler::new();
            let _ = a.push(&hdr(false, 1000, 10), &[0x7C, 0x81, 0x01]);
            // seq 11 lost; seq 12 (marker) arrives, then silence
            assert!(a.push(&hdr(true, 1000, 12), &[0x7C, 0x41, 0x02]).is_none());
            assert_eq!(a.loss_drops, 0);
            let deadline = a.stall_deadline().expect("stall deadline armed");
            // Before timeout: should not flush yet
            assert!(a.flush_stalled(deadline - Duration::from_millis(1)).is_none());
            assert_eq!(a.loss_drops, 0);
            // At/after timeout: flushes past gap and increments loss_drops without newer marker
            assert!(a.flush_stalled(deadline).is_none());
            assert_eq!(a.loss_drops, 1);
            assert!(a.stall_deadline().is_none());
            // Recovery IDR at seq 13 arrives on in-order fast path
            let idr = a.push(&hdr(true, 2000, 13), &[0x65, 0xAA, 0xBB]).expect("recovery IDR");
            assert!(idr.is_keyframe);
            assert_eq!(a.loss_drops, 1);
        }

        // HEVC
        {
            let mut a = HevcAssembler::new();
            let _ = a.push(&hdr(false, 1000, 10), &[0x62, 0x01, 0x81, 0x01]);
            assert!(a.push(&hdr(true, 1000, 12), &[0x62, 0x01, 0x41, 0x02]).is_none());
            let deadline = a.stall_deadline().expect("stall deadline armed");
            assert!(a.flush_stalled(deadline).is_none());
            assert_eq!(a.loss_drops, 1);
            let idr = a.push(&hdr(true, 2000, 13), &[0x26, 0x01, 0xAA]).expect("recovery HEVC IDR");
            assert!(idr.is_keyframe);
            assert_eq!(a.loss_drops, 1);
        }

        // AV1
        {
            let mut a = Av1Assembler::new();
            let _ = a.push(&hdr(false, 1000, 10), &[0x50, 0x30, 0x30, 0x01]);
            assert!(a.push(&hdr(true, 1000, 12), &[0x90, 0x02]).is_none());
            let deadline = a.stall_deadline().expect("stall deadline armed");
            assert!(a.flush_stalled(deadline).is_none());
            assert_eq!(a.loss_drops, 1);
            let idr = a.push(&hdr(true, 2000, 13), &[0x18, 0x30, 0x10, 0xAA]).expect("recovery AV1 IDR");
            assert!(idr.is_keyframe);
            assert_eq!(a.loss_drops, 1);
        }
    }

    #[test]
    fn reorder_stats_separate_healed_abandoned_and_late() {
        let nal = [0x41u8, 0xAA];
        let mut a = H264Assembler::new();
        for (marker, ts, seq) in [(false, 1000, 1), (true, 1000, 3), (false, 1000, 2)] {
            let _ = a.push(&hdr(marker, ts, seq), &nal);
        }
        assert_eq!(a.reorder_stats(), ReorderStats { gaps_opened: 1, gaps_healed: 1, late_packets: 0 });
        assert_eq!(a.loss_drops, 0);

        for (marker, ts, seq) in [(false, 2000, 4), (true, 2000, 6), (true, 3000, 7)] {
            let _ = a.push(&hdr(marker, ts, seq), &nal);
        }
        assert_eq!(a.loss_drops, 1);
        assert!(a.push(&hdr(false, 2000, 5), &nal).is_none());
        assert_eq!(a.reorder_stats(), ReorderStats { gaps_opened: 2, gaps_healed: 1, late_packets: 1 });
    }

    #[test]
    fn in_order_packets_never_allocate_reorder_slots() {
        let mut a = HevcAssembler::new();
        for seq in 1..=200u16 {
            let _ = a.push(&hdr(seq % 10 == 0, (seq as u32 / 10) * 1500, seq), &[0x02, 0x01, 0xAA, 0xBB]);
        }
        assert_eq!(a.reorder.slots.capacity(), 0);
        assert_eq!(a.reorder_stats(), ReorderStats::default());
    }
}
