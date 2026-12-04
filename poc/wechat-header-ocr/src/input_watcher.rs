use crate::crop::{bgra_len, max_rgb_diff};

const INK_CHANNEL_DELTA: u8 = 24;
const DRAFT_MASK_CHANNEL_DELTA: u8 = 16;
const MIN_INK_PIXELS_AT_96_DPI: u64 = 12;
const MIN_INK_SPAN_DIP: u64 = 8;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct InkMetrics {
    pub ink_pixels: usize,
    pub span_x: usize,
    pub has_change: bool,
}

#[allow(
    dead_code,
    reason = "Retain the boolean input-text predicate alongside the metrics API"
)]
pub fn has_input_text(pixels: &[u8], width: i32, height: i32, dpi: u32) -> bool {
    measure_input_ink(pixels, width, height, dpi).has_change
}

pub fn measure_input_ink(pixels: &[u8], width: i32, height: i32, dpi: u32) -> InkMetrics {
    if !valid_ink_frame(pixels, width, height, dpi) {
        return InkMetrics::default();
    }
    let width = width as usize;
    let height = height as usize;
    let background = estimate_background_rgb(pixels, width, height);
    measure_changed_pixels(pixels, width, height, dpi, |_| &background)
}

fn estimate_background_rgb(pixels: &[u8], width: usize, height: usize) -> [u8; 3] {
    let stride = width * 4;
    // Sample the inner perimeter so a contrasting one-pixel frame cannot become the background.
    let mut histograms = [[0usize; 256]; 3];
    let mut samples = 0;
    let mut sample = |x: usize, y: usize| {
        let offset = y * stride + x * 4;
        for (histogram, &value) in histograms.iter_mut().zip(&pixels[offset..offset + 3]) {
            histogram[value as usize] += 1;
        }
        samples += 1;
    };
    for x in 1..width - 1 {
        sample(x, 1);
        sample(x, height - 2);
    }
    for y in 2..height - 2 {
        sample(1, y);
        sample(width - 2, y);
    }
    histograms.map(|histogram| {
        let mut count = 0;
        histogram
            .iter()
            .position(|&frequency| {
                count += frequency;
                count > samples / 2
            })
            .expect("inner perimeter has pixels") as u8
    })
}

pub fn input_diff_metrics(
    current: &[u8],
    baseline: &[u8],
    width: i32,
    height: i32,
    dpi: u32,
) -> InkMetrics {
    if !valid_ink_frame(current, width, height, dpi) || current.len() != baseline.len() {
        return InkMetrics::default();
    }
    measure_changed_pixels(current, width as usize, height as usize, dpi, |offset| {
        &baseline[offset..offset + 3]
    })
}

fn valid_ink_frame(pixels: &[u8], width: i32, height: i32, dpi: u32) -> bool {
    width >= 4 && height >= 4 && dpi != 0 && bgra_len(width, height) == Some(pixels.len())
}

fn min_ink_pixels(dpi: u32) -> u64 {
    u64::from(dpi)
        .pow(2)
        .saturating_mul(MIN_INK_PIXELS_AT_96_DPI)
        .div_ceil(96 * 96)
}

fn measure_changed_pixels<'a>(
    pixels: &[u8],
    width: usize,
    height: usize,
    dpi: u32,
    reference_pixel: impl Fn(usize) -> &'a [u8],
) -> InkMetrics {
    let mut ink_pixels = 0;
    let mut min_x = width;
    let mut max_x = 0usize;
    let stride = width * 4;
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let offset = y * stride + x * 4;
            let pixel = &pixels[offset..offset + 3];
            let reference = reference_pixel(offset);
            if max_rgb_diff(pixel, reference) >= INK_CHANNEL_DELTA {
                ink_pixels += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }

    let span_x = max_x.saturating_sub(min_x);
    let min_span = (MIN_INK_SPAN_DIP * u64::from(dpi)).div_ceil(96);
    InkMetrics {
        ink_pixels,
        span_x,
        has_change: ink_pixels as u64 >= min_ink_pixels(dpi) && span_x as u64 >= min_span,
    }
}

#[derive(Clone)]
pub struct DraftFrame {
    pub pixels: Vec<u8>,
    pub width: i32,
    pub height: i32,
}

pub struct SendClear {
    pub draft: DraftFrame,
    pub baseline: DraftFrame,
    pub peer_name: Option<String>,
}

pub fn isolate_draft_changes(draft: &DraftFrame, baseline: &DraftFrame, dpi: u32) -> DraftFrame {
    let (width, height) = (draft.width, draft.height);
    if (baseline.width, baseline.height) != (width, height)
        || draft.pixels.len() != baseline.pixels.len()
        || !valid_ink_frame(&draft.pixels, width, height, dpi)
    {
        return draft.clone();
    }
    let (width, height) = (width as usize, height as usize);
    let [b, g, r] = estimate_background_rgb(&draft.pixels, width, height);
    let background = [b, g, r, 255];
    let mut mask: Vec<_> = draft
        .pixels
        .chunks_exact(4)
        .zip(baseline.pixels.chunks_exact(4))
        .map(|(pixel, reference)| max_rgb_diff(pixel, reference) >= DRAFT_MASK_CHANNEL_DELTA)
        .collect();
    let radius = (3 * u64::from(dpi) / 96).max(2) as usize;
    let mut horizontal = vec![false; mask.len()];
    dilate_mask_axis(&mask, &mut horizontal, width, height, radius, true);
    dilate_mask_axis(&horizontal, &mut mask, width, height, radius, false);

    let mut isolated = draft.clone();
    for (pixel, keep) in isolated.pixels.chunks_exact_mut(4).zip(mask) {
        if keep {
            pixel[3] = 255;
        } else {
            pixel.copy_from_slice(&background);
        }
    }
    isolated
}

fn dilate_mask_axis(
    source: &[bool],
    target: &mut [bool],
    width: usize,
    height: usize,
    radius: usize,
    horizontal: bool,
) {
    let (lines, length, line_stride, step) = if horizontal {
        (height, width, width, 1)
    } else {
        (width, height, 1, width)
    };
    for line in 0..lines {
        let offset = line * line_stride;
        // Slide a clipped window over the row or column, adding and removing one sample at a time.
        let mut count = (0..radius.min(length))
            .filter(|&i| source[offset + i * step])
            .count();
        for i in 0..length {
            if i + radius < length {
                count += usize::from(source[offset + (i + radius) * step]);
            }
            target[offset + i * step] = count != 0;
            if i >= radius {
                count -= usize::from(source[offset + (i - radius) * step]);
            }
        }
    }
}

#[derive(Default)]
pub struct VisualSendClear {
    last_header_hash: Option<u64>,
    last_peer_name: Option<String>,
    baseline_frame: Option<DraftFrame>,
    draft_frame: Option<DraftFrame>,
}

impl VisualSendClear {
    pub fn header_changed(&self, header_hash: u64) -> bool {
        self.last_header_hash != Some(header_hash)
    }

    pub fn peer_name(&self) -> Option<&str> {
        self.last_peer_name.as_deref()
    }

    pub fn observe(
        &mut self,
        header_hash: u64,
        recognized_peer: Option<String>,
        frame: DraftFrame,
        dpi: u32,
    ) -> Option<SendClear> {
        if self.header_changed(header_hash) {
            self.baseline_frame = None;
            self.last_header_hash = Some(header_hash);
            self.last_peer_name = recognized_peer;
        }

        let (width, height) = (frame.width, frame.height);
        if !valid_ink_frame(&frame.pixels, width, height, dpi) {
            self.baseline_frame = None;
            self.draft_frame = None;
            return None;
        }
        let Some(baseline) = self
            .baseline_frame
            .as_ref()
            .filter(|baseline| (baseline.width, baseline.height) == (width, height))
        else {
            self.baseline_frame = Some(frame);
            self.draft_frame = None;
            return None;
        };

        let (draft, baseline) = if !input_diff_metrics(
            &frame.pixels,
            &baseline.pixels,
            width,
            height,
            dpi,
        )
        .has_change
        {
            (self.draft_frame.take()?, baseline.clone())
        } else if significant_ink_loss(&frame, baseline, dpi, self.draft_frame.is_some()) {
            // The first frame can already contain an unsent draft.
            let old_baseline = self.baseline_frame.replace(frame.clone());
            (self.draft_frame.take().or(old_baseline)?, frame)
        } else {
            self.draft_frame = Some(frame);
            return None;
        };
        Some(SendClear {
            draft,
            baseline,
            peer_name: self.last_peer_name.clone(),
        })
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

fn significant_ink_loss(
    current: &DraftFrame,
    baseline: &DraftFrame,
    dpi: u32,
    has_draft: bool,
) -> bool {
    let (width, height) = (baseline.width, baseline.height);
    let baseline_ink = measure_input_ink(&baseline.pixels, width, height, dpi);
    if !baseline_ink.has_change && !has_draft {
        return false;
    }

    let current_ink = measure_input_ink(&current.pixels, width, height, dpi);
    let lost_ink = baseline_ink
        .ink_pixels
        .saturating_sub(current_ink.ink_pixels);
    (baseline_ink.has_change && !current_ink.has_change)
        || (lost_ink as u64 >= min_ink_pixels(dpi)
            && lost_ink >= (baseline_ink.ink_pixels * 3).div_ceil(5))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: i32 = 80;
    const HEIGHT: i32 = 40;

    fn frame(background: u8) -> DraftFrame {
        DraftFrame {
            pixels: [background, background, background, 255].repeat((WIDTH * HEIGHT) as usize),
            width: WIDTH,
            height: HEIGHT,
        }
    }

    fn paint(frame: &mut DraftFrame, x: i32, y: i32, color: [u8; 3]) {
        let offset = ((y * frame.width + x) * 4) as usize;
        frame.pixels[offset..offset + 3].copy_from_slice(&color);
    }

    fn text_frame(background: u8, color: [u8; 3]) -> DraftFrame {
        let mut frame = frame(background);
        paint_text(&mut frame, color);
        frame
    }

    fn paint_text(frame: &mut DraftFrame, color: [u8; 3]) {
        for x in [5, 6, 12, 13, 24, 25, 33, 34] {
            for y in 6..21 {
                paint(frame, x, y, color);
            }
        }
    }

    fn frame_with_static_chrome() -> DraftFrame {
        let mut frame = frame(245);
        for x in [5, 6, 12, 13] {
            for y in 2..5 {
                paint(&mut frame, x, y, [32; 3]);
            }
        }
        for x in [56, 57, 63, 64, 70, 71] {
            for y in 32..37 {
                paint(&mut frame, x, y, [32; 3]);
            }
        }
        frame
    }

    fn has_text(frame: &DraftFrame, dpi: u32) -> bool {
        has_input_text(&frame.pixels, frame.width, frame.height, dpi)
    }

    #[test]
    fn light_and_dark_blank_frames_ignore_the_outer_border() {
        for (background, border) in [(245, 32), (28, 235)] {
            let mut blank = frame(background);
            assert!(!has_text(&blank, 96));
            for x in 0..WIDTH {
                paint(&mut blank, x, 0, [border; 3]);
                paint(&mut blank, x, HEIGHT - 1, [border; 3]);
            }
            for y in 0..HEIGHT {
                paint(&mut blank, 0, y, [border; 3]);
                paint(&mut blank, WIDTH - 1, y, [border; 3]);
            }
            assert!(!has_text(&blank, 120));
        }
    }

    #[test]
    fn a_caret_or_sparse_noise_does_not_count_as_text() {
        for (background, ink) in [(245, 32), (28, 235)] {
            let mut blank = frame(background);
            paint(&mut blank, 5, 5, [ink; 3]);
            paint(&mut blank, 50, 5, [ink; 3]);
            assert!(!has_text(&blank, 96));
            for dpi in [96, 144, 192] {
                let mut caret = frame(background);
                let max_caret_width = 4 * dpi as i32 / 96;
                for x in 5..5 + max_caret_width {
                    for y in 4..30 {
                        paint(&mut caret, x, y, [ink; 3]);
                    }
                    assert!(!has_text(&caret, dpi));
                }
            }
        }
    }

    #[test]
    fn detects_multicharacter_strokes_using_the_largest_channel_delta() {
        assert!(has_text(&text_frame(245, [221, 245, 245]), 120));
        assert!(has_text(&text_frame(28, [28, 28, 52]), 144));
        assert!(!has_text(&text_frame(28, [51, 51, 51]), 96));
    }

    #[test]
    fn caret_rejection_span_scales_with_dpi() {
        for (span_x, at_96_dpi, at_144_dpi) in [
            (7, false, false),
            (8, true, false),
            (11, true, false),
            (12, true, true),
        ] {
            let mut narrow = frame(245);
            for x in [5, 5 + span_x] {
                for y in 6..21 {
                    paint(&mut narrow, x, y, [20; 3]);
                }
            }
            assert_eq!(has_text(&narrow, 96), at_96_dpi);
            assert_eq!(has_text(&narrow, 144), at_144_dpi);
        }
    }

    #[test]
    fn metrics_count_inner_rgb_changes_and_report_pixel_span() {
        let baseline = frame(245);
        let mut current = frame(245);
        for x in [5, 13] {
            for y in 6..12 {
                paint(&mut current, x, y, [245, 245, 221]);
            }
        }
        for x in 0..WIDTH {
            paint(&mut current, x, 0, [20; 3]);
        }
        paint(&mut current, 50, 7, [222; 3]);
        current.pixels[((7 * WIDTH + 60) * 4 + 3) as usize] = 0;
        let expected = InkMetrics {
            ink_pixels: 12,
            span_x: 8,
            has_change: true,
        };
        assert_eq!(
            measure_input_ink(&current.pixels, WIDTH, HEIGHT, 96),
            expected
        );
        assert_eq!(
            input_diff_metrics(&current.pixels, &baseline.pixels, WIDTH, HEIGHT, 96),
            expected
        );
        assert_eq!(
            input_diff_metrics(&current.pixels, &baseline.pixels, WIDTH, HEIGHT, 144),
            InkMetrics {
                has_change: false,
                ..expected
            }
        );
        assert_eq!(
            input_diff_metrics(&current.pixels, &[], WIDTH, HEIGHT, 96),
            InkMetrics::default()
        );
    }

    #[test]
    fn isolates_light_and_dark_strokes_and_keeps_antialiased_edges() {
        for (background, toolbar, stroke, edge) in [(245, 32, 20, 233), (30, 160, 226, 42)] {
            let mut baseline = frame(background);
            for x in [5, 6, 12, 13, 20, 21, 28, 29] {
                for y in 2..6 {
                    paint(&mut baseline, x, y, [toolbar; 3]);
                }
            }
            for x in 0..WIDTH {
                paint(&mut baseline, x, 0, [toolbar; 3]);
            }
            let mut draft = baseline.clone();
            let mut expected = frame(background);
            for (x, y, color) in [
                (10, 15, [stroke; 3]),
                (20, 20, [background, background, background.abs_diff(16)]),
                (24, 24, [edge; 3]),
                (10, 19, [edge; 3]),
                (0, HEIGHT - 1, [stroke; 3]),
            ] {
                paint(&mut draft, x, y, color);
                paint(&mut expected, x, y, color);
            }
            paint(&mut draft, 25, 25, [edge; 3]);
            draft.pixels[((15 * WIDTH + 10) * 4 + 3) as usize] = 0;
            let isolated = isolate_draft_changes(&draft, &baseline, 144);
            assert_eq!((isolated.width, isolated.height), (WIDTH, HEIGHT));
            assert_eq!(isolated.pixels, expected.pixels);
        }
    }

    #[test]
    fn isolate_ignores_alpha_only_changes_and_preserves_an_invalid_draft() {
        let baseline = frame(245);
        let mut draft = baseline.clone();
        draft.pixels[3] = 0;
        assert_eq!(
            isolate_draft_changes(&draft, &baseline, 96).pixels,
            baseline.pixels
        );
        let mut invalid_baseline = baseline.clone();
        invalid_baseline.width -= 1;
        assert_eq!(
            isolate_draft_changes(&draft, &invalid_baseline, 96).pixels,
            draft.pixels
        );
        draft.pixels.pop();
        assert_eq!(
            isolate_draft_changes(&draft, &baseline, 96).pixels,
            draft.pixels
        );
    }

    #[test]
    fn clearing_the_same_conversation_submits_only_the_latest_draft_once() {
        let mut watcher = VisualSendClear::default();
        assert!(
            watcher
                .observe(1, Some("张三".into()), text_frame(245, [20; 3]), 96)
                .is_none()
        );
        let mut latest = text_frame(245, [20; 3]);
        for x in [40, 41, 54, 55] {
            for y in 6..21 {
                paint(&mut latest, x, y, [20; 3]);
            }
        }
        let expected = latest.pixels.clone();
        assert!(watcher.observe(1, None, latest, 96).is_none());
        let clear = watcher.observe(1, None, frame(245), 96).unwrap();
        assert_eq!(clear.peer_name.as_deref(), Some("张三"));
        assert_eq!(clear.draft.pixels, expected);
        assert_eq!(clear.baseline.pixels, frame(245).pixels);
        assert!(watcher.observe(1, None, frame(245), 96).is_none());
    }

    #[test]
    fn switching_conversations_while_clearing_discards_the_draft() {
        let mut watcher = VisualSendClear::default();
        watcher.observe(1, Some("张三".into()), frame(245), 96);
        watcher.observe(1, None, text_frame(245, [20; 3]), 96);
        assert!(watcher.draft_frame.is_some());
        assert!(
            watcher
                .observe(2, Some("李四".into()), frame(245), 96)
                .is_none()
        );
        assert_eq!(watcher.peer_name(), Some("李四"));
        assert!(watcher.observe(2, None, frame(245), 96).is_none());
    }

    #[test]
    fn losing_focus_clears_the_peer_and_draft() {
        let mut watcher = VisualSendClear::default();
        watcher.observe(1, Some("张三".into()), frame(245), 96);
        watcher.observe(1, None, text_frame(245, [20; 3]), 96);
        watcher.reset();
        assert!(watcher.header_changed(1));
        assert_eq!(watcher.peer_name(), None);
        assert!(watcher.baseline_frame.is_none());
        assert!(watcher.draft_frame.is_none());
        assert!(
            watcher
                .observe(1, Some("张三".into()), frame(245), 96)
                .is_none()
        );
    }

    #[test]
    fn static_toolbar_and_send_button_do_not_prevent_send_clear() {
        let mut watcher = VisualSendClear::default();
        let empty = frame_with_static_chrome;
        assert!(has_text(&empty(), 96));
        assert!(
            watcher
                .observe(1, Some("张三".into()), empty(), 96)
                .is_none()
        );
        assert!(watcher.observe(1, None, empty(), 96).is_none());
        assert!(watcher.draft_frame.is_none());

        let mut typed = empty();
        for x in [5, 13] {
            for y in 6..21 {
                paint(&mut typed, x, y, [20; 3]);
            }
        }
        assert!(has_text(&typed, 96));
        let expected = typed.pixels.clone();
        assert!(watcher.observe(1, None, typed, 96).is_none());
        assert!(watcher.draft_frame.is_some());

        let clear = watcher.observe(1, None, empty(), 96).unwrap();
        assert_eq!(clear.peer_name.as_deref(), Some("张三"));
        assert_eq!(clear.draft.pixels, expected);
        assert_eq!(clear.baseline.pixels, empty().pixels);
        assert!(watcher.draft_frame.is_none());
        assert!(watcher.observe(1, None, empty(), 96).is_none());
    }

    #[test]
    fn blinking_caret_on_static_chrome_never_queues_a_draft_or_commit() {
        let with_caret = || {
            let mut frame = frame_with_static_chrome();
            for x in 44..47 {
                for y in 4..30 {
                    paint(&mut frame, x, y, [20; 3]);
                }
            }
            frame
        };
        for initial in [frame_with_static_chrome(), with_caret()] {
            let mut watcher = VisualSendClear::default();
            watcher.observe(1, None, initial, 96);
            for current in [with_caret(), frame_with_static_chrome(), with_caret()] {
                assert!(watcher.observe(1, None, current, 96).is_none());
                assert!(watcher.draft_frame.is_none());
            }
        }
    }

    #[test]
    fn clearing_a_preexisting_draft_submits_the_baseline_and_rearms() {
        for empty in [|| frame(245), frame_with_static_chrome] {
            let mut watcher = VisualSendClear::default();
            let mut draft = empty();
            paint_text(&mut draft, [20; 3]);
            let expected = draft.pixels.clone();
            assert!(watcher.observe(1, Some("李四".into()), draft, 96).is_none());
            assert!(watcher.draft_frame.is_none());

            let clear = watcher.observe(1, None, empty(), 96).unwrap();
            assert_eq!(clear.peer_name.as_deref(), Some("李四"));
            assert_eq!(clear.draft.pixels, expected);
            assert_eq!(clear.baseline.pixels, empty().pixels);
            assert_eq!(
                watcher.baseline_frame.as_ref().unwrap().pixels,
                empty().pixels
            );
            assert!(watcher.observe(1, None, empty(), 96).is_none());

            let mut next_draft = empty();
            paint_text(&mut next_draft, [30; 3]);
            assert!(watcher.observe(1, None, next_draft, 96).is_none());
            assert!(watcher.observe(1, None, empty(), 96).is_some());
        }
    }

    #[test]
    fn changing_frame_dimensions_replaces_the_baseline_and_discards_the_draft() {
        let mut watcher = VisualSendClear::default();
        watcher.observe(1, Some("张三".into()), frame(245), 96);
        watcher.observe(1, None, text_frame(245, [20; 3]), 96);
        assert!(watcher.draft_frame.is_some());

        let resized = DraftFrame {
            pixels: [245, 245, 245, 255].repeat(((WIDTH + 1) * HEIGHT) as usize),
            width: WIDTH + 1,
            height: HEIGHT,
        };
        assert!(watcher.observe(1, None, resized, 96).is_none());
        assert_eq!(watcher.baseline_frame.as_ref().unwrap().width, WIDTH + 1);
        assert!(watcher.draft_frame.is_none());
        assert_eq!(watcher.peer_name(), Some("张三"));
    }
}
