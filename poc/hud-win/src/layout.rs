#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn point(x: i32, y: i32) -> Self {
        Self::new(x, y, x, y)
    }

    pub fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnchorSource {
    Caret,
    FocusedControl,
    Mouse,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Anchors {
    pub caret: Option<Rect>,
    pub focused_control: Option<Rect>,
    pub mouse: Option<Rect>,
}

impl Anchors {
    pub fn preferred(self) -> Option<(AnchorSource, Rect)> {
        self.caret
            .map(|rect| (AnchorSource::Caret, rect))
            .or_else(|| {
                self.focused_control
                    .map(|rect| (AnchorSource::FocusedControl, rect))
            })
            .or_else(|| self.mouse.map(|rect| (AnchorSource::Mouse, rect)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkArea {
    pub rect: Rect,
    pub dpi: u32,
}

pub const RECALL_SIZE_DIP: (i32, i32) = (492, 296);
pub const WHISPER_SIZE_DIP: (i32, i32) = (392, 142);

pub fn scale(dip: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((i64::from(dip) * i64::from(dpi) + 48) / 96).min(i64::from(i32::MAX)) as i32
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Placement {
    pub rect: Rect,
    pub above: bool,
}

/// Anchor and work-area coordinates are physical screen pixels. Size and gap are DIPs.
pub fn place_recall(anchor: Rect, work: WorkArea) -> Option<Placement> {
    let (width, height) = fitted_size(work, RECALL_SIZE_DIP)?;
    let gap = i64::from(scale(8, work.dpi));
    let bounds = work.rect;
    let top = i64::from(bounds.top);
    let bottom = i64::from(bounds.bottom);
    let below_y = i64::from(anchor.bottom).clamp(top, bottom) + gap;
    let above_edge = i64::from(anchor.top).clamp(top, bottom) - gap;
    let above = bottom - below_y < i64::from(height);
    let ideal_y = if above {
        above_edge - i64::from(height)
    } else {
        below_y
    };
    let x = anchor.left.clamp(bounds.left, bounds.right - width);
    let y = ideal_y.clamp(top, bottom - i64::from(height)) as i32;
    Some(Placement {
        rect: Rect::new(x, y, x + width, y + height),
        above,
    })
}

pub fn place_whisper(work: WorkArea) -> Option<Rect> {
    let (width, height) = fitted_size(work, WHISPER_SIZE_DIP)?;
    let inset = scale(16, work.dpi);
    let right = work
        .rect
        .right
        .saturating_sub(inset)
        .max(work.rect.left + width);
    let bottom = work
        .rect
        .bottom
        .saturating_sub(inset)
        .max(work.rect.top + height);
    Some(Rect::new(right - width, bottom - height, right, bottom))
}

fn fitted_size(work: WorkArea, (width, height): (i32, i32)) -> Option<(i32, i32)> {
    let width = scale(width, work.dpi)
        .clamp(1, i32::MAX)
        .min(work.rect.width());
    let height = scale(height, work.dpi)
        .clamp(1, i32::MAX)
        .min(work.rect.height());
    (width > 0 && height > 0).then_some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_on_negative_origin_monitor_and_respects_taskbar() {
        let work = WorkArea {
            rect: Rect::new(-1920, -240, -80, 800),
            dpi: 96,
        };
        let placement = place_recall(Rect::new(-100, 760, -98, 788), work).unwrap();
        assert!(placement.above);
        assert_eq!(placement.rect, Rect::new(-572, 456, -80, 752));
        assert_eq!(place_whisper(work).unwrap().right, -96);
    }

    #[test]
    fn scales_size_and_gap_on_a_high_dpi_monitor() {
        let work = WorkArea {
            rect: Rect::new(1920, 40, 4480, 1440),
            dpi: 144,
        };
        let placement = place_recall(Rect::new(1940, 60, 1942, 82), work).unwrap();
        assert!(!placement.above);
        assert_eq!(placement.rect, Rect::new(1940, 94, 2678, 538));
        assert_eq!(scale(9, 120), 11);
    }

    #[test]
    fn clamps_the_entire_panel_when_neither_side_fits() {
        let work = WorkArea {
            rect: Rect::new(5, 30, 249, 220),
            dpi: 192,
        };
        assert_eq!(
            place_recall(Rect::point(900, 125), work).unwrap().rect,
            work.rect
        );
        assert_eq!(place_whisper(work), Some(work.rect));
        assert!(
            place_recall(
                Rect::point(0, 0),
                WorkArea {
                    rect: Rect::point(0, 0),
                    dpi: 0
                }
            )
            .is_none()
        );
    }

    #[test]
    fn prefers_caret_then_focused_control_then_mouse() {
        let mut anchors = Anchors {
            caret: Some(Rect::point(1, 1)),
            focused_control: Some(Rect::new(3, 4, 8, 9)),
            mouse: Some(Rect::point(10, 10)),
        };
        assert_eq!(anchors.preferred().unwrap().0, AnchorSource::Caret);
        anchors.caret = None;
        assert_eq!(anchors.preferred().unwrap().0, AnchorSource::FocusedControl);
        anchors.focused_control = None;
        assert_eq!(anchors.preferred().unwrap().0, AnchorSource::Mouse);
    }
}
