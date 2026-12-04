use crate::crop::bgra_len;

const INK_CHANNEL_DELTA: u8 = 24;
const MIN_INK_PIXELS_AT_96_DPI: u64 = 12;
const MIN_INK_SPAN_DIP: u64 = 14;

pub fn has_input_text(pixels: &[u8], width: i32, height: i32, dpi: u32) -> bool {
    if width < 4 || height < 4 || dpi == 0 || bgra_len(width, height) != Some(pixels.len()) {
        return false;
    }
    let width = width as usize;
    let height = height as usize;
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
    let background = histograms.map(|histogram| {
        let mut count = 0;
        histogram
            .iter()
            .position(|&frequency| {
                count += frequency;
                count > samples / 2
            })
            .expect("inner perimeter has pixels") as u8
    });

    let dpi = u64::from(dpi);
    let min_ink = dpi
        .pow(2)
        .saturating_mul(MIN_INK_PIXELS_AT_96_DPI)
        .div_ceil(96 * 96);
    let min_span = (MIN_INK_SPAN_DIP * dpi).div_ceil(96);
    let mut ink = 0;
    let mut min_x = width;
    let mut max_x = 0;
    for row in pixels.chunks_exact(stride).skip(1).take(height - 2) {
        for (x, pixel) in row.chunks_exact(4).enumerate().skip(1).take(width - 2) {
            if pixel[0].abs_diff(background[0]) >= INK_CHANNEL_DELTA
                || pixel[1].abs_diff(background[1]) >= INK_CHANNEL_DELTA
                || pixel[2].abs_diff(background[2]) >= INK_CHANNEL_DELTA
            {
                ink += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                if ink >= min_ink && (max_x - min_x) as u64 >= min_span {
                    return true;
                }
            }
        }
    }
    false
}

pub struct DraftFrame {
    pub pixels: Vec<u8>,
    pub width: i32,
    pub height: i32,
}

pub struct SendClear {
    pub draft: DraftFrame,
    pub peer_name: Option<String>,
}

#[derive(Default)]
pub struct VisualSendClear {
    last_header_hash: Option<u64>,
    last_peer_name: Option<String>,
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
            self.draft_frame = None;
            self.last_header_hash = Some(header_hash);
            self.last_peer_name = recognized_peer;
        }

        if has_input_text(&frame.pixels, frame.width, frame.height, dpi) {
            self.draft_frame = Some(frame);
            None
        } else {
            self.draft_frame.take().map(|draft| SendClear {
                draft,
                peer_name: self.last_peer_name.clone(),
            })
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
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
        for x in [5, 6, 12, 13, 24, 25, 33, 34] {
            for y in 6..21 {
                paint(&mut frame, x, y, color);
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
            let mut caret = frame(background);
            for x in [5, 6] {
                for y in 4..30 {
                    paint(&mut caret, x, y, [ink; 3]);
                }
                assert!(!has_text(&caret, 96));
                assert!(!has_text(&caret, 144));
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
        let mut narrow = frame(245);
        for x in [5, 21] {
            for y in 6..21 {
                paint(&mut narrow, x, y, [20; 3]);
            }
        }
        assert!(has_text(&narrow, 96));
        assert!(!has_text(&narrow, 144));
    }

    #[test]
    fn clearing_the_same_conversation_submits_only_the_latest_draft_once() {
        let mut watcher = VisualSendClear::default();
        assert!(
            watcher
                .observe(1, Some("张三".into()), text_frame(245, [20; 3]), 96)
                .is_none()
        );
        let latest = text_frame(245, [40; 3]);
        let expected = latest.pixels.clone();
        assert!(watcher.observe(1, None, latest, 96).is_none());
        let clear = watcher.observe(1, None, frame(245), 96).unwrap();
        assert_eq!(clear.peer_name.as_deref(), Some("张三"));
        assert_eq!(clear.draft.pixels, expected);
        assert!(watcher.observe(1, None, frame(245), 96).is_none());
    }

    #[test]
    fn switching_conversations_while_clearing_discards_the_draft() {
        let mut watcher = VisualSendClear::default();
        watcher.observe(1, Some("张三".into()), text_frame(245, [20; 3]), 96);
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
        watcher.observe(1, Some("张三".into()), text_frame(245, [20; 3]), 96);
        watcher.reset();
        assert!(watcher.header_changed(1));
        assert_eq!(watcher.peer_name(), None);
        assert!(
            watcher
                .observe(1, Some("张三".into()), frame(245), 96)
                .is_none()
        );
    }
}
