//! Video decoding for broadcast codecs.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};

use rust_h264::nal::{self as avc, NalUnitType, parse_sps_info};
use rust_h264::threading::ThreadedDecoder;

use crate::gpu::{self, Card};
use crate::hevc::{self, Messages, Sequence};
use crate::shape;
use crate::ts::Codec;

#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 4:2:0 planes.
    pub planes: [Samples; 3],
    pub bit_depth: u8,
    pub colour: Colour,
    pub interlaced: bool,
    /// For interlaced video: the lower field comes first.
    pub lower_first: bool,
    /// Width over height as it should be shown, when the stream says so.
    pub aspect: Option<f32>,
    /// 90 kHz ticks.
    pub pts: Option<i64>,
    /// Set if the decoder shows the picture itself. The planes are empty then.
    pub kept: Option<gpu::Kept>,
}

/// One plane of a picture. Above 8 bits, each sample takes two bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Samples {
    Bytes(Vec<u8>),
    Words(Vec<u16>),
}

impl Samples {
    /// The samples as they are laid out in memory.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(samples) => samples,
            Self::Words(samples) => bytemuck::cast_slice(samples),
        }
    }
}

/// How samples turn into red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// How samples turn into brightness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curve {
    Standard,
    /// High dynamic range with absolute brightness (HDR10).
    Pq,
    /// High dynamic range with relative brightness.
    Hlg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub matrix: Matrix,
    pub curve: Curve,
}

impl Colour {
    /// What broadcasts of this height use unless they say otherwise.
    pub fn usual(height: u32) -> Self {
        let matrix = if height < 720 {
            Matrix::Bt601
        } else {
            Matrix::Bt709
        };
        Self {
            matrix,
            curve: Curve::Standard,
        }
    }

    /// Follows the code points that H.265 headers give.
    fn coded(height: u32, transfer: Option<u32>, matrix: Option<u32>) -> Self {
        let usual = Self::usual(height);
        Self {
            matrix: match matrix {
                Some(1) => Matrix::Bt709,
                Some(5 | 6) => Matrix::Bt601,
                Some(9 | 10) => Matrix::Bt2020,
                _ => usual.matrix,
            },
            curve: match transfer {
                Some(16) => Curve::Pq,
                Some(18) => Curve::Hlg,
                _ => usual.curve,
            },
        }
    }
}

/// Decodes one access unit at a time, returning frames in display order.
pub trait VideoDecoder: Send {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>);
    /// Returns frames that became ready since the last call.
    fn collect(&mut self, _out: &mut Vec<Frame>) {}
    fn flush(&mut self, out: &mut Vec<Frame>);
    /// Pieces of the stream that could not be decoded.
    fn errors(&self) -> u64;
    /// Whether to leave out pictures that no other picture needs, because
    /// decoding cannot keep up.
    fn hurry(&mut self, _on: bool) {}
    /// Whether the graphics card does the work at the moment.
    fn on_graphics_card(&self) -> bool {
        false
    }
}

/// Returns `None` when there is no decoder for `codec` yet.
pub fn decoder(codec: Codec) -> Option<Box<dyn VideoDecoder>> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let threads = cores.clamp(2, 6);
    match codec {
        Codec::H264 => Some(Box::new(H264::new(threads))),
        Codec::Hevc => {
            // 4K needs everything there is. Pictures often wait for each other,
            // so a few more threads than cores keep the processor busy.
            Some(Box::new(Hevc::new((cores + cores / 3).clamp(2, 16))))
        }
        Codec::Mpeg2Video => Some(Box::new(Mpeg2::default())),
        _ => None,
    }
}

/// Reunites frames with timestamps, for decoders that do not carry them.
///
/// Frames leave in display order, which is timestamp order, so each frame takes
/// the smallest timestamp outstanding. A lost picture or timestamp would shift
/// every later frame, so each match is checked against the picture order count.
/// How many timestamps are outstanding says nothing: with several threads that
/// depends on how busy the computer is.
#[derive(Default)]
struct Timestamps {
    waiting: BinaryHeap<Reverse<i64>>,
    /// Timestamps of pictures that restart the order count.
    restarts: VecDeque<i64>,
    /// Order count and timestamp of the last frame.
    last: Option<(i32, i64)>,
    /// Order count and timestamp steps between recent frames.
    step: Option<(i64, i64)>,
    /// Frames in a row that agreed with `step`, and that did not.
    steady: u32,
    odd: u32,
}

impl Timestamps {
    /// Agreeing frames needed before `step` is trusted.
    const STEADY: u32 = 3;
    /// Disagreeing frames after which the frame rate must have changed.
    const ODD: u32 = 8;
    const SECOND: i64 = 90_000;

    fn push(&mut self, pts: i64, restart: bool) {
        self.waiting.push(Reverse(pts));
        if restart {
            self.restarts.push_back(pts);
        }
    }

    fn next(&self) -> Option<i64> {
        self.waiting.peek().map(|Reverse(pts)| *pts)
    }

    fn drop_before(&mut self, pts: i64) {
        while self.next().is_some_and(|next| next < pts) {
            self.waiting.pop();
        }
    }

    /// The timestamp of the next frame, whose picture order count is `order`.
    fn pop(&mut self, order: i32) -> Option<i64> {
        let Some((last_order, last_pts)) = self.last else {
            let pts = self.waiting.pop()?.0;
            self.last = Some((order, pts));
            return Some(pts);
        };
        let orders = i64::from(order) - i64::from(last_order);
        let pts = if orders > 0 {
            self.pop_expected(orders, last_pts)
        } else {
            while self.restarts.front().is_some_and(|pts| *pts <= last_pts) {
                self.restarts.pop_front();
            }
            if let Some(start) = self.restarts.front().copied()
                && start - last_pts < Self::SECOND
            {
                self.restarts.pop_front();
                self.drop_before(start);
            }
            self.waiting.pop().map(|Reverse(pts)| pts)
        }?;
        self.last = Some((order, pts));
        Some(pts)
    }

    fn pop_expected(&mut self, orders: i64, last_pts: i64) -> Option<i64> {
        if let Some((step_orders, step_pts)) = self.step
            && self.steady >= Self::STEADY
        {
            let expected = last_pts + orders * step_pts / step_orders;
            let near = |pts: i64| (pts - expected).abs() < step_pts / 2;
            if self.next().is_some_and(near) {
                self.odd = 0;
            } else {
                self.odd += 1;
                if self.odd > Self::ODD {
                    (self.step, self.steady, self.odd) = (None, 0, 0);
                } else if self.waiting.iter().any(|Reverse(pts)| near(*pts)) {
                    // Pictures that gave no frame left their timestamps behind.
                    self.drop_before(expected - step_pts / 2);
                } else if self.next().is_none_or(|next| next > expected) {
                    // This frame's own timestamp was lost.
                    return Some(expected);
                }
            }
            return self.waiting.pop().map(|Reverse(pts)| pts);
        }
        let pts = self.waiting.pop()?.0;
        let step = (orders, pts - last_pts);
        // Frame rates such as 59.94 give steps that differ by rounding.
        let agrees = self
            .step
            .is_some_and(|(o, p)| o == step.0 && (p - step.1).abs() <= 2);
        if agrees {
            self.steady += 1;
        } else {
            self.steady = 0;
            self.step = (step.1 > 0).then_some(step);
        }
        Some(pts)
    }
}

/// Finds a clean starting point. After joining mid-stream, the first key frame
/// can be followed by frames that display before it and need earlier data.
#[derive(Default)]
struct Start {
    begun: bool,
    pts: Option<i64>,
}

impl Start {
    /// Whether to decode this unit.
    fn accept(&mut self, key: bool, pts: Option<i64>) -> bool {
        if !self.begun && key {
            self.begun = true;
            self.pts = pts;
        }
        self.begun
    }

    /// Whether the frame at `pts` is complete.
    fn shows(&self, pts: Option<i64>) -> bool {
        !matches!((self.pts, pts), (Some(start), Some(pts)) if pts < start)
    }
}

/// Hands a stream to the graphics card for as long as that works.
struct Helper {
    codec: Codec,
    card: Option<Box<dyn Card>>,
    /// Whether the graphics card may still be of use on this channel.
    try_card: bool,
    errors: u64,
}

impl Helper {
    fn new(codec: Codec) -> Self {
        Self {
            codec,
            card: None,
            try_card: true,
            errors: 0,
        }
    }

    /// Decides at the first starting point whether to use the graphics card.
    fn choose(&mut self, size: (u32, u32)) {
        if self.try_card && self.card.is_none() {
            self.card = gpu::open(self.codec, size, true);
            self.try_card = self.card.is_some();
        }
    }

    /// Returns `None` if the processor has to decode this. After a failure it
    /// also has to, from the next starting point on.
    fn decode(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        size: (u32, u32),
    ) -> Option<(Vec<gpu::Picture>, Result<(), gpu::GivenUp>)> {
        let mut pictures = Vec::new();
        let result = self.card.as_mut()?.decode(data, pts, size, &mut pictures);
        if result.is_err() {
            self.errors = self.errors();
            (self.card, self.try_card) = (None, false);
        }
        Some((pictures, result))
    }

    fn collect(&mut self) -> Vec<gpu::Picture> {
        let mut pictures = Vec::new();
        if let Some(card) = &mut self.card {
            // The next unit will meet the same failure.
            let _ = card.collect(&mut pictures);
        }
        pictures
    }

    /// Decoding can only go on at a starting point after this.
    fn finish(&mut self) -> Vec<gpu::Picture> {
        let mut pictures = Vec::new();
        self.errors = self.errors();
        if let Some(mut card) = self.card.take() {
            card.finish(&mut pictures);
        }
        pictures
    }

    fn errors(&self) -> u64 {
        self.errors + self.card.as_ref().map_or(0, |card| card.errors())
    }
}

struct H264 {
    helper: Helper,
    /// Width and height, once a sequence header came.
    size: (u32, u32),
    decoder: ThreadedDecoder,
    timestamps: Timestamps,
    start: Start,
    interlaced: bool,
    aspect: Option<f32>,
    fields: Fields,
    errors: u64,
}

impl H264 {
    fn new(threads: usize) -> Self {
        Self {
            helper: Helper::new(Codec::H264),
            size: (0, 0),
            decoder: ThreadedDecoder::new(threads),
            timestamps: Timestamps::default(),
            start: Start::default(),
            interlaced: false,
            aspect: None,
            fields: Fields::default(),
            errors: 0,
        }
    }

    fn emit(&mut self, frames: Vec<rust_h264::decoder::Frame>, out: &mut Vec<Frame>) {
        for f in frames {
            let picture = gpu::Picture {
                width: f.width,
                height: f.height,
                planes: [f.y, f.u, f.v].map(Samples::Bytes),
                bit_depth: f.bit_depth,
                pts: self.timestamps.pop(f.pic_order_cnt),
                kept: None,
            };
            self.show(picture, out);
        }
    }

    fn show(&self, f: gpu::Picture, out: &mut Vec<Frame>) {
        if self.start.shows(f.pts) {
            out.push(Frame {
                width: f.width,
                height: f.height,
                planes: f.planes,
                bit_depth: f.bit_depth,
                colour: Colour::usual(f.height),
                interlaced: self.interlaced,
                lower_first: false,
                aspect: self.aspect,
                pts: f.pts,
                kept: f.kept,
            });
        }
    }
}

/// Recognises the second field of a frame, which can arrive as its own unit,
/// half a frame later. The shortest whole frame of interlaced video is 3003
/// ticks.
#[derive(Default)]
struct Fields {
    /// Timestamp of the last unit, unless it completed a pair.
    first: Option<i64>,
}

impl Fields {
    fn is_second(&mut self, interlaced: bool, pts: i64) -> bool {
        let second = interlaced
            && self
                .first
                .is_some_and(|first| (1..=2000).contains(&(pts - first)));
        // The next frame is also half a frame after a second field, so a
        // completed pair must not be compared with what follows it.
        self.first = (!second).then_some(pts);
        second
    }
}

impl VideoDecoder for H264 {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        let nals = avc::parse_annex_b(data);
        let has_sps = nals.iter().any(|n| n.nal_unit_type == NalUnitType::Sps);
        // Broadcasters repeat the sequence header at every point where decoding
        // can begin, whether or not that picture is an IDR.
        if !self.start.accept(has_sps, pts) {
            return;
        }
        for sps in nals.iter().filter(|n| n.nal_unit_type == NalUnitType::Sps) {
            if let Ok(info) = parse_sps_info(sps) {
                self.size = (info.width, info.height);
                self.interlaced = !info.progressive;
                self.aspect = shape::h264_sample(&sps.rbsp)
                    .and_then(|sample| shape::aspect((info.width, info.height), sample));
            }
        }
        self.helper.choose(self.size);
        if let Some((pictures, result)) = self.helper.decode(data, pts, self.size) {
            for picture in pictures {
                self.show(picture, out);
            }
            if result.is_err() {
                self.start = Start::default();
                // This may well be a starting point itself.
                self.decode(data, pts, out);
            }
            return;
        }
        if let Some(pts) = pts
            && !self.fields.is_second(self.interlaced, pts)
        {
            let restart = nals
                .iter()
                .any(|n| n.nal_unit_type == NalUnitType::SliceIdr);
            self.timestamps.push(pts, restart);
        }
        for nal in &nals {
            match self.decoder.decode_nal(nal) {
                Ok(frames) => self.emit(frames, out),
                Err(_) => self.errors += 1,
            }
        }
    }

    fn collect(&mut self, out: &mut Vec<Frame>) {
        for picture in self.helper.collect() {
            self.show(picture, out);
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        let restarts = self.on_graphics_card();
        for picture in self.helper.finish() {
            self.show(picture, out);
        }
        if restarts {
            self.start = Start::default();
        }
        let frames = self.decoder.flush();
        self.emit(frames, out);
    }

    fn errors(&self) -> u64 {
        self.errors + self.helper.errors()
    }

    fn on_graphics_card(&self) -> bool {
        self.helper.card.is_some()
    }
}

/// Decodes on the graphics card where possible. Joining a stream at a point
/// that is no key picture, and anything the graphics card cannot do, takes the
/// processor.
struct Hevc {
    engine: Engine,
    threads: usize,
    /// Whether the graphics card may still be of use on this channel.
    try_card: bool,
    timestamps: Timestamps,
    start: Start,
    sequence: Sequence,
    /// The transfer curve preferred over the one in the sequence header.
    transfer: Option<u32>,
    pairs: Pairs,
    hurry: bool,
    /// The highest layer seen. Pictures there are not needed by other layers.
    top_layer: u8,
    errors: u64,
}

enum Engine {
    /// Chosen once there is a picture to start with.
    None,
    Processor(Box<rust_h265::Decoder>),
    Card(Box<dyn Card>),
}

impl Hevc {
    fn new(threads: usize) -> Self {
        Self {
            engine: Engine::None,
            threads,
            try_card: true,
            timestamps: Timestamps::default(),
            start: Start::default(),
            sequence: Sequence::default(),
            transfer: None,
            pairs: Pairs::default(),
            hurry: false,
            top_layer: 0,
            errors: 0,
        }
    }

    /// Picks what decodes from here on. Leaving the processor for the graphics
    /// card is only possible at a key picture.
    fn choose_engine(&mut self, key: bool, pts: Option<i64>, out: &mut Vec<Frame>) {
        if self.try_card && key && !self.on_graphics_card() {
            if let Some(card) = gpu::open(Codec::Hevc, self.sequence.size, !self.sequence.fields) {
                self.flush(out);
                self.start = Start::default();
                self.start.accept(true, pts);
                self.engine = Engine::Card(card);
                return;
            }
            self.try_card = false;
        }
        if matches!(self.engine, Engine::None) {
            self.timestamps = Timestamps::default();
            self.engine = Engine::Processor(Box::new(
                rust_h265::Decoder::new()
                    .with_display_order()
                    .with_threads(self.threads),
            ));
        }
    }

    /// Goes back to the processor, which begins at the next starting point.
    fn leave_card(&mut self) {
        if let Engine::Card(card) = &self.engine {
            self.errors += card.errors();
        }
        self.engine = Engine::None;
        self.try_card = false;
        self.start = Start::default();
        self.pairs = Pairs::default();
    }

    fn decode_on_processor(
        &mut self,
        nals: &[rust_h265::NalUnit],
        restart: bool,
        pts: Option<i64>,
        out: &mut Vec<Frame>,
    ) {
        if let Some(pts) = pts {
            self.timestamps.push(pts, restart);
        }
        let mut frames = Vec::new();
        let Engine::Processor(decoder) = &mut self.engine else {
            return;
        };
        for nal in nals {
            match decoder.decode_nal(nal) {
                Ok(frame) => frames.extend(frame),
                Err(_) => self.errors += 1,
            }
            frames.extend(std::iter::from_fn(|| decoder.next_output()));
        }
        while decoder.next_error().is_some() {
            self.errors += 1;
        }
        for frame in frames {
            self.emit_from_processor(frame, out);
        }
    }

    fn emit_from_processor(&mut self, f: rust_h265::Frame, out: &mut Vec<Frame>) {
        let pts = self.timestamps.pop(f.pic_order_cnt);
        if f.chroma_format_idc != 1 {
            return;
        }
        let picture = gpu::Picture {
            width: f.width,
            height: f.height,
            planes: [f.y, f.u, f.v].map(|plane| match plane {
                rust_h265::PixelData::U8(p) => Samples::Bytes(p),
                rust_h265::PixelData::U16(p) => Samples::Words(p),
            }),
            bit_depth: f.bit_depth,
            pts,
            kept: None,
        };
        self.emit(picture, out);
    }

    fn emit(&mut self, f: gpu::Picture, out: &mut Vec<Frame>) {
        if !self.start.shows(f.pts) {
            return;
        }
        let fields = self.sequence.fields;
        let height = if fields { f.height * 2 } else { f.height };
        let transfer = self.transfer.or(self.sequence.colour.map(|c| c.0));
        let frame = Frame {
            width: f.width,
            height,
            planes: f.planes,
            bit_depth: f.bit_depth,
            colour: Colour::coded(height, transfer, self.sequence.colour.map(|c| c.1)),
            interlaced: fields,
            lower_first: false,
            aspect: self
                .sequence
                .sample
                .and_then(|sample| shape::aspect((f.width, height), sample)),
            pts: f.pts,
            kept: f.kept,
        };
        if fields {
            out.extend(self.pairs.join(frame));
        } else {
            out.push(frame);
        }
    }
}

/// Joins pictures that hold one field each into whole interlaced frames.
#[derive(Default)]
struct Pairs {
    /// Whether the field with this timestamp is the lower one.
    lower: BTreeMap<i64, bool>,
    /// The first field of a frame, and whether it is the lower one.
    first: Option<(Frame, bool)>,
}

impl Pairs {
    fn note(&mut self, pts: i64, lower: bool) {
        self.lower.insert(pts, lower);
        while self.lower.len() > 64 {
            self.lower.pop_first();
        }
    }

    /// Takes the next field, whose height is already that of the frame. Returns
    /// a frame once it is complete. A field without a partner is left out.
    fn join(&mut self, field: Frame) -> Option<Frame> {
        let noted = field.pts.and_then(|pts| self.lower.remove(&pts));
        let Some((first, first_lower)) = self.first.take() else {
            self.first = Some((field, noted.unwrap_or(false)));
            return None;
        };
        let lower = noted.unwrap_or(!first_lower);
        let near = match (first.pts, field.pts) {
            (Some(a), Some(b)) => (1..=2000).contains(&(b - a)),
            _ => true,
        };
        if lower == first_lower || !near || first.planes[0].len() != field.planes[0].len() {
            self.first = Some((field, lower));
            return None;
        }
        let (upper, under) = if first_lower {
            (&field, &first)
        } else {
            (&first, &field)
        };
        let width = first.width as usize;
        let plane = |n: usize, width| upper.planes[n].weave(&under.planes[n], width);
        Some(Frame {
            planes: [
                plane(0, width),
                plane(1, width.div_ceil(2)),
                plane(2, width.div_ceil(2)),
            ],
            lower_first: first_lower,
            ..first
        })
    }
}

impl Samples {
    fn len(&self) -> usize {
        match self {
            Self::Bytes(samples) => samples.len(),
            Self::Words(samples) => samples.len(),
        }
    }

    /// Alternates lines of `self` with lines of `under`.
    fn weave(&self, under: &Self, width: usize) -> Self {
        fn lines<T: Copy>(a: &[T], b: &[T], width: usize) -> Vec<T> {
            let mut out = Vec::with_capacity(a.len() + b.len());
            for (a, b) in a.chunks(width.max(1)).zip(b.chunks(width.max(1))) {
                out.extend_from_slice(a);
                out.extend_from_slice(b);
            }
            out
        }
        match (self, under) {
            (Self::Bytes(a), Self::Bytes(b)) => Self::Bytes(lines(a, b, width)),
            (Self::Words(a), Self::Words(b)) => Self::Words(lines(a, b, width)),
            _ => self.clone(),
        }
    }
}

impl VideoDecoder for Hevc {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        let nals = rust_h265::parse_annex_b(data);
        let mut messages = Messages::default();
        let mut has_header = false;
        for nal in &nals {
            match nal.nal_unit_type {
                rust_h265::NalUnitType::Sps => {
                    has_header = true;
                    if let Some(sequence) = hevc::sequence(&nal.rbsp) {
                        self.sequence = sequence;
                    }
                }
                rust_h265::NalUnitType::PrefixSei => messages.read(&nal.rbsp, &self.sequence),
                _ => {}
            }
        }
        if messages.transfer.is_some() {
            self.transfer = messages.transfer;
        }
        let picture = nals.iter().find(|n| n.nal_unit_type.is_vcl());
        let key = picture.is_some_and(|p| p.nal_unit_type.is_irap());
        // Some channels never send a key picture, only marked starting points.
        if !self
            .start
            .accept(key || (has_header && messages.recovery), pts)
        {
            return;
        }
        self.choose_engine(key, pts, out);
        if !self.start.shows(pts) {
            // The decoder skips pictures that need data from before the start,
            // which would leave their timestamps behind.
            return;
        }
        if let Some(picture) = picture {
            self.top_layer = self.top_layer.max(picture.temporal_id);
            if self.hurry && picture.temporal_id == self.top_layer && is_unneeded(data) {
                return;
            }
        }
        if let (Some(pts), Some(lower)) = (pts, messages.lower) {
            self.pairs.note(pts, lower);
        }
        let Engine::Card(card) = &mut self.engine else {
            let restart = hevc_has_picture(data, 16..=20);
            self.decode_on_processor(&nals, restart, pts, out);
            return;
        };
        let mut pictures = Vec::new();
        let result = card.decode(data, pts, self.sequence.size, &mut pictures);
        for picture in pictures {
            self.emit(picture, out);
        }
        if result.is_err() {
            self.leave_card();
            // This may well be a starting point itself.
            self.decode(data, pts, out);
        }
    }

    fn collect(&mut self, out: &mut Vec<Frame>) {
        if let Engine::Card(card) = &mut self.engine {
            let mut pictures = Vec::new();
            // The next unit will meet the same failure.
            let _ = card.collect(&mut pictures);
            for picture in pictures {
                self.emit(picture, out);
            }
        }
    }

    /// Decoding can only go on at a starting point after this.
    fn flush(&mut self, out: &mut Vec<Frame>) {
        match std::mem::replace(&mut self.engine, Engine::None) {
            Engine::None => {}
            Engine::Processor(mut decoder) => {
                while let Some(frame) = decoder.flush() {
                    self.emit_from_processor(frame, out);
                }
            }
            Engine::Card(mut card) => {
                let mut pictures = Vec::new();
                card.finish(&mut pictures);
                self.errors += card.errors();
                for picture in pictures {
                    self.emit(picture, out);
                }
            }
        }
        self.start = Start::default();
    }

    fn errors(&self) -> u64 {
        match &self.engine {
            Engine::Card(card) => self.errors + card.errors(),
            _ => self.errors,
        }
    }

    fn on_graphics_card(&self) -> bool {
        matches!(self.engine, Engine::Card(_))
    }

    fn hurry(&mut self, on: bool) {
        self.hurry = on;
    }
}

/// Whether an Annex B unit holds a picture of one of these types. Decoding can
/// begin at 16 to 21, of which 16 to 20 restart the picture order count.
fn hevc_has_picture(data: &[u8], types: std::ops::RangeInclusive<u8>) -> bool {
    data.windows(4)
        .any(|w| w[..3] == [0, 0, 1] && types.contains(&(w[3] >> 1 & 0x3f)))
}

/// Whether no picture of the same layer needs this H.265 picture: its type is
/// even and below 16.
fn is_unneeded(data: &[u8]) -> bool {
    data.windows(4)
        .filter(|w| w[..3] == [0, 0, 1])
        .map(|w| w[3] >> 1 & 0x3f)
        .find(|kind| *kind < 32)
        .is_some_and(|kind| kind < 16 && kind % 2 == 0)
}

struct Mpeg2 {
    helper: Helper,
    /// What the headers say, for pictures from the graphics card.
    info: Option<filmcraft_mpeg2v::SequenceInfo>,
    scans: Scans,
    decoder: filmcraft_mpeg2v::Decoder,
    start: Start,
    /// When the next frame is due if the stream does not say.
    next: Option<i64>,
    card_times: CardTimes,
    errors: u64,
}

/// How the lines of a picture belong together in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Scan {
    interlaced: bool,
    lower_first: bool,
    /// The first field is shown once more at the end.
    extra_field: bool,
}

/// Remembers how each picture is to be shown while it is being decoded.
#[derive(Default)]
struct Scans {
    waiting: BTreeMap<i64, Scan>,
    last: Scan,
}

impl Scans {
    /// Notes what the headers in an access unit say.
    fn read(&mut self, data: &[u8], pts: Option<i64>) {
        let unit = filmcraft_mpeg2v::scan_access_unit(data);
        let Some((_, Some(coding))) = unit.pictures.first() else {
            return;
        };
        self.last = Scan {
            interlaced: !coding.progressive_frame,
            lower_first: !coding.progressive_frame && !coding.top_field_first,
            extra_field: coding.repeat_first_field,
        };
        if let Some(pts) = pts {
            self.waiting.insert(pts, self.last);
        }
        while self.waiting.len() > 64 {
            self.waiting.pop_first();
        }
    }

    fn take(&mut self, pts: Option<i64>) -> Scan {
        pts.and_then(|pts| self.waiting.remove(&pts))
            .unwrap_or(self.last)
    }
}

/// Fills in timestamps that are missing or repeated. The hardware decides how
/// many pictures it makes: some turn each interlaced frame into two.
#[derive(Default)]
struct CardTimes {
    /// As the hardware gave it.
    given: Option<i64>,
    last: Option<i64>,
    /// Time from one picture to the next.
    step: Option<i64>,
}

impl CardTimes {
    /// The longest time that one picture is shown for.
    const LONGEST: i64 = 6000;

    fn fill(&mut self, pts: Option<i64>) -> Option<i64> {
        let time = match pts.filter(|pts| self.given != Some(*pts)) {
            Some(pts) => {
                let step = self.given.map(|given| pts - given);
                self.step = step
                    .filter(|step| (1..=Self::LONGEST).contains(step))
                    .or(self.step);
                self.given = Some(pts);
                // What was filled in may have gone too far.
                match self.last {
                    Some(last) if (last - 90_000..=last).contains(&pts) => last + 1,
                    _ => pts,
                }
            }
            // Half a frame at 25 frames a second, until there is a better guess.
            None => self.last? + self.step.unwrap_or(1800),
        };
        self.last = Some(time);
        self.last
    }
}

impl Default for Mpeg2 {
    fn default() -> Self {
        Self {
            helper: Helper::new(Codec::Mpeg2Video),
            info: None,
            scans: Scans::default(),
            decoder: filmcraft_mpeg2v::Decoder::default(),
            start: Start::default(),
            next: None,
            card_times: CardTimes::default(),
            errors: 0,
        }
    }
}

impl Mpeg2 {
    /// Stands for a missing timestamp, as the decoder carries a plain number.
    const NONE: i64 = i64::MIN;

    /// The timestamp of a frame. Broadcasters may leave timestamps out, and a
    /// second picture in one unit repeats the first one's.
    fn time(&mut self, pts: i64, rate: Option<(u32, u32)>, extra_field: bool) -> Option<i64> {
        let pts = match self.next {
            Some(next) if pts < next - Self::EARLY => next,
            _ if pts == Self::NONE => return None,
            _ => pts,
        };
        let (frames, seconds) = rate.filter(|r| r.0 > 0).unwrap_or((25, 1));
        let field = 45_000 * i64::from(seconds) / i64::from(frames);
        self.next = Some(pts + field * if extra_field { 3 } else { 2 });
        Some(pts)
    }

    /// Timestamps may come this much before they are due through rounding.
    const EARLY: i64 = 900;

    fn emit(&mut self, pictures: Vec<filmcraft_mpeg2v::Picture>, out: &mut Vec<Frame>) {
        for p in pictures {
            let scan = Scan {
                interlaced: !p.progressive_frame,
                lower_first: !p.progressive_frame && !p.top_field_first,
                extra_field: p.repeat_first_field,
            };
            let pts = self.time(p.pts, p.info.frame_rate, scan.extra_field);
            let picture = gpu::Picture {
                width: p.width,
                height: p.height,
                planes: [p.y, p.cb, p.cr].map(Samples::Bytes),
                bit_depth: 8,
                pts,
                kept: None,
            };
            if p.chroma == filmcraft_mpeg2v::ChromaFormat::Yuv420 {
                self.show(picture, scan, &p.info, out);
            }
        }
    }

    fn emit_from_card(&mut self, pictures: Vec<gpu::Picture>, out: &mut Vec<Frame>) {
        let Some(info) = self.info.clone() else {
            return;
        };
        for mut picture in pictures {
            let scan = self.scans.take(picture.pts);
            picture.pts = self.card_times.fill(picture.pts);
            self.show(picture, scan, &info, out);
        }
    }

    fn show(
        &mut self,
        p: gpu::Picture,
        scan: Scan,
        info: &filmcraft_mpeg2v::SequenceInfo,
        out: &mut Vec<Frame>,
    ) {
        let pts = p.pts;
        if !self.start.shows(pts) {
            return;
        }
        let aspect = info.dar.unwrap_or((
            p.width.saturating_mul(info.sar.0),
            p.height.saturating_mul(info.sar.1),
        ));
        out.push(Frame {
            width: p.width,
            height: p.height,
            bit_depth: p.bit_depth,
            interlaced: scan.interlaced,
            lower_first: scan.lower_first,
            aspect: (aspect.0 > 0 && aspect.1 > 0).then_some(aspect.0 as f32 / aspect.1 as f32),
            pts,
            planes: p.planes,
            kept: p.kept,
            colour: Colour::usual(p.height),
        });
    }
}

impl VideoDecoder for Mpeg2 {
    fn decode(&mut self, data: &[u8], pts: Option<i64>, out: &mut Vec<Frame>) {
        // Broadcasters repeat the sequence header before each key picture.
        let key = data.windows(4).any(|w| w == [0, 0, 1, 0xb3]);
        if !self.start.accept(key, pts) {
            return;
        }
        if key && let Some(info) = filmcraft_mpeg2v::probe(data) {
            if info.mpeg2 && info.chroma == filmcraft_mpeg2v::ChromaFormat::Yuv420 {
                self.helper.choose((info.width, info.height));
            }
            self.info = Some(info);
        }
        if self.on_graphics_card() {
            self.scans.read(data, pts);
        }
        let size = self.info.as_ref().map_or((0, 0), |i| (i.width, i.height));
        if let Some((pictures, result)) = self.helper.decode(data, pts, size) {
            self.emit_from_card(pictures, out);
            if result.is_err() {
                self.start = Start::default();
                // This may well be a starting point itself.
                self.decode(data, pts, out);
            }
            return;
        }
        match self.decoder.decode(data, pts.unwrap_or(Self::NONE)) {
            Ok(pictures) => self.emit(pictures, out),
            Err(_) => self.errors += 1,
        }
    }

    fn collect(&mut self, out: &mut Vec<Frame>) {
        let pictures = self.helper.collect();
        self.emit_from_card(pictures, out);
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        let restarts = self.on_graphics_card();
        let pictures = self.helper.finish();
        self.emit_from_card(pictures, out);
        if restarts {
            self.start = Start::default();
        }
        let pictures = self.decoder.flush();
        self.emit(pictures, out);
    }

    fn errors(&self) -> u64 {
        self.errors + self.helper.errors() + self.decoder.errors() as u64
    }

    fn on_graphics_card(&self) -> bool {
        self.helper.card.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = 3600;

    /// Decodes `count` pictures in display order, with `behind` still in the
    /// decoder at each step, and returns the wrong timestamps. `lost` pictures
    /// give no frame, and `unstamped` ones come without a timestamp.
    fn mismatches(
        count: i64,
        behind: impl Fn(i64) -> usize,
        restart_every: i64,
        lost: &[i64],
        unstamped: &[i64],
    ) -> Vec<(i64, Option<i64>)> {
        let mut t = Timestamps::default();
        let mut decoding = VecDeque::new();
        let mut wrong = Vec::new();
        for n in 0..count {
            if !unstamped.contains(&n) {
                t.push(n * FRAME, n % restart_every == 0);
            }
            if !lost.contains(&n) {
                decoding.push_back(n);
            }
            while decoding.len() > behind(n) {
                let frame = decoding.pop_front().unwrap();
                let pts = t.pop((frame % restart_every) as i32 * 2);
                if pts != Some(frame * FRAME) {
                    wrong.push((frame, pts));
                }
            }
        }
        wrong
    }

    #[test]
    fn frames_take_timestamps_in_display_order() {
        let mut t = Timestamps::default();
        for pts in [0, 300, 100, 200] {
            t.push(pts, false);
        }
        assert_eq!(
            [t.pop(0), t.pop(2), t.pop(4)],
            [Some(0), Some(100), Some(200)]
        );
    }

    #[test]
    fn timestamps_do_not_depend_on_how_far_behind_the_decoder_is() {
        // The computer becomes busy after a while.
        let behind = |n| if n < 300 { 4 } else { 9 };
        assert_eq!(mismatches(1500, behind, i64::MAX, &[], &[]), []);
        assert_eq!(mismatches(1500, behind, 32, &[], &[]), []);
    }

    #[test]
    fn recovers_from_pictures_that_gave_no_frame() {
        assert_eq!(mismatches(200, |_| 6, i64::MAX, &[90, 91, 120], &[]), []);
        // Lost just before the order count restarts, which hides the gap.
        assert_eq!(mismatches(200, |_| 6, 32, &[62, 63, 100], &[]), []);
    }

    #[test]
    fn recovers_from_a_missing_timestamp() {
        assert_eq!(mismatches(200, |_| 6, i64::MAX, &[], &[90, 120]), []);
    }

    #[test]
    fn accepts_a_new_frame_rate() {
        let mut t = Timestamps::default();
        let mut pts = 0;
        for n in 0..100 {
            pts += if n < 50 {
                3600
            } else {
                1501 + i64::from(n % 2)
            };
            t.push(pts, false);
            let found = t.pop(n * 2);
            if !(50..70).contains(&n) {
                assert_eq!(found, Some(pts), "frame {n}");
            }
        }
    }

    #[test]
    fn starts_at_a_key_frame_and_hides_what_precedes_it() {
        let mut s = Start::default();
        assert!(!s.accept(false, Some(10)));
        assert!(s.accept(true, Some(50)));
        assert!(s.accept(false, Some(30)));
        assert!(!s.shows(Some(30)));
        assert!(s.shows(Some(50)));
        assert!(s.shows(None));
    }

    #[test]
    fn recognises_second_fields() {
        let seconds = |interlaced, units: &[i64]| -> Vec<bool> {
            let mut fields = Fields::default();
            units
                .iter()
                .map(|pts| fields.is_second(interlaced, *pts))
                .collect()
        };
        assert_eq!(seconds(true, &[3600, 5400]), [false, true]);
        assert_eq!(seconds(true, &[3600, 7200, 3600]), [false; 3]);
        // A frame straight after a pair is not part of it, whether it comes as
        // one unit or two.
        assert_eq!(
            seconds(true, &[0, 1800, 3600, 7200, 9000, 10800, 12600]),
            [false, true, false, false, true, false, true]
        );
        // 720p50 frames are as close together as fields.
        assert_eq!(seconds(false, &[3600, 5400]), [false, false]);
    }

    #[test]
    fn mpeg2_fills_in_missing_and_repeated_timestamps() {
        let mut d = Mpeg2::default();
        let rate = Some((25, 1));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), None);
        assert_eq!(d.time(1000, rate, false), Some(1000));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), Some(4600));
        assert_eq!(d.time(4600, rate, false), Some(8200));
        // Slightly early is only rounding, and later is a gap.
        assert_eq!(d.time(11_799, rate, true), Some(11_799));
        assert_eq!(d.time(Mpeg2::NONE, rate, false), Some(17_199));
        assert_eq!(d.time(90_000, rate, false), Some(90_000));
    }

    #[test]
    fn follows_the_pace_of_the_hardware() {
        let filled = |given: &[Option<i64>]| {
            let mut times = CardTimes::default();
            given
                .iter()
                .map(|pts| times.fill(*pts).unwrap_or(-1))
                .collect::<Vec<_>>()
        };
        // Two pictures for each interlaced frame.
        assert_eq!(
            filled(&[Some(0), Some(0), Some(3600), Some(5400), Some(7200)]),
            [0, 1800, 3600, 5400, 7200]
        );
        // One for each, with a time missing and one repeated.
        assert_eq!(
            filled(&[None, Some(0), Some(3600), None, Some(10_800), Some(10_800)]),
            [-1, 0, 3600, 7200, 10_800, 14_400]
        );
        // Going too far must not last.
        assert_eq!(
            filled(&[Some(0), Some(3600), Some(3600), Some(7200), Some(10_800)]),
            [0, 3600, 7200, 7201, 10_800]
        );
    }

    /// A field two samples wide and two lines high, in a frame of four lines.
    fn field(pts: i64, value: u8) -> Frame {
        Frame {
            width: 2,
            height: 4,
            planes: [vec![value; 4], vec![value; 1], vec![value; 1]].map(Samples::Bytes),
            bit_depth: 8,
            colour: Colour::usual(4),
            interlaced: true,
            lower_first: false,
            aspect: None,
            pts: Some(pts),
            kept: None,
        }
    }

    #[test]
    fn joins_fields_into_frames() {
        let mut pairs = Pairs::default();
        for (pts, lower) in [(0, true), (1800, false), (5400, true), (9000, false)] {
            pairs.note(pts, lower);
        }
        // The lower field comes first here, but its lines still go below.
        assert!(pairs.join(field(0, 1)).is_none());
        let frame = pairs.join(field(1800, 2)).unwrap();
        assert_eq!(frame.planes[0].as_bytes(), [2, 2, 1, 1, 2, 2, 1, 1]);
        assert_eq!(frame.planes[1].as_bytes(), [2, 1]);
        assert_eq!((frame.pts, frame.lower_first), (Some(0), true));
        // A field whose partner was lost must not pair with the next frame.
        assert!(pairs.join(field(5400, 3)).is_none());
        assert!(pairs.join(field(9000, 4)).is_none());
        let frame = pairs.join(field(10_800, 5)).unwrap();
        assert_eq!((frame.pts, frame.lower_first), (Some(9000), false));
    }

    #[test]
    fn follows_the_colours_in_the_header() {
        let colour = |height, codes: Option<(u32, u32)>| {
            let c = Colour::coded(height, codes.map(|c| c.0), codes.map(|c| c.1));
            (c.matrix, c.curve)
        };
        assert_eq!(colour(2160, Some((16, 9))), (Matrix::Bt2020, Curve::Pq));
        assert_eq!(colour(2160, Some((18, 9))), (Matrix::Bt2020, Curve::Hlg));
        assert_eq!(colour(576, Some((1, 1))), (Matrix::Bt709, Curve::Standard));
        assert_eq!(colour(576, None), (Matrix::Bt601, Curve::Standard));
        // 2 means unspecified.
        assert_eq!(colour(1080, Some((2, 2))), (Matrix::Bt709, Curve::Standard));
    }

    #[test]
    fn finds_pictures_that_can_be_left_out() {
        let unit = |kind: u8| [0, 0, 1, 35 << 1, 1, 0, 0, 1, kind << 1, 1];
        assert!(is_unneeded(&unit(0)));
        assert!(is_unneeded(&unit(8)));
        assert!(!is_unneeded(&unit(1)));
        assert!(!is_unneeded(&unit(20)));
    }

    #[test]
    fn finds_hevc_key_pictures() {
        assert!(hevc_has_picture(&[0, 0, 0, 1, 19 << 1, 1, 0], 16..=21));
        assert!(!hevc_has_picture(&[0, 0, 0, 1, 1 << 1, 1, 0], 16..=21));
    }
}
