use std::{
    io::Write,
    mem::size_of,
    sync::{
        Arc, Mutex,
        atomic::AtomicUsize,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use tiny_http::{Request, Response, Server};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BITMAP, DT_CALCRECT, GdiFlush, GetCurrentObject, GetDC, GetObjectW, GetPixel, HDC,
            MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromWindow, OBJ_BITMAP, OBJ_BRUSH,
            OBJ_FONT, OBJ_PEN, ReleaseDC,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetCapture, VK_A, VK_ESCAPE, VK_RETURN, VK_V},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, EnumThreadWindows, GW_HWNDPREV, GWL_EXSTYLE,
                GetClassInfoW, GetClassNameW, GetWindow, GetWindowLongPtrW,
                GetWindowThreadProcessId, HTCLIENT, HTTRANSPARENT, IsWindow, IsWindowVisible,
                MA_NOACTIVATE, SW_HIDE, SendMessageW, ShowWindow, WINDOW_EX_STYLE, WM_KEYDOWN,
                WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
                WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

use crate::{
    config::{
        BackendMode, BuiltinPreset, ConfigUpdate, ExternalLocalUpdate, GuiConfig, LastLocalTarget,
        TranslateEnterMode, TranslateTarget,
    },
    inference::{
        coordination::CompileCoordinator,
        routing::{ExecutionSource, VerifiedLocalTarget},
    },
    rime::RimeContext,
    rime_pipe::{
        AnchorRect, RimeContextSources, RimeTranslateBridge, TranslatePayload, TranslateScopeKind,
        WindowKey, foreground_window,
    },
    test_support::ScratchDir,
    translate::{
        StreamError, provider_tag, translate_with_agent_draft_and_target,
        translation_agent_for_target,
    },
};

use super::{
    ACTION_ROW_HEIGHT, BODY_FLAGS, CLASS, DIVIDER_GAP, FADE_H, FADE_IN_START_ALPHA, FadeAnim,
    ICON_GAP, ICON_SIZE, MENU_CLASS, MIN_CARD_WIDTH, PAD_X, PAD_Y, POD_MARGIN, POD_PAD,
    PRIMARY_GAP, RESIZE_ANIM_MS, SCROLLBAR_W, STATUS_GAP, STATUS_W, TOOLTIP_CLASS, TOOLTIP_DELAY,
    TranslateCoordinator, TranslatePauseScope, TranslatePauseSnapshot, TranslatePauseState,
    WM_MOUSELEAVE, ease_out_cubic, hwnd,
    placement::{
        WeaselFallback, WeaselWindow, avoid_obstacles, clamp_position, default_placement,
        drag_position, fallback_left_placement, fallback_max_width, overlap_area, placement_anchor,
        precise_input, weasel_candidate_windows, work_area,
    },
    rect, scaled,
    state::{
        Action, ActionCallbacks, BUTTONS, Button, Draft, DraftRequest, FocusTarget, HoverTarget,
        PauseOption, RefinePhase, SendKind, Shared, State, StatusKind, Translation, View,
        action_loop, resolve_send_translation, tooltip_for, translation_loop,
    },
    surface::{
        DibSurface, Font, FontCache, Panel, ScrollDrag, SurfaceCache, ThemePalette, bgra, blend,
        contrast, draw_text, measure_card, rgb, toolbar_width,
    },
    window::{
        Hud, MENU_ITEMS, OwnedWindow, PauseMenu, TimerMode, WindowClass, menu_proc,
        position_window, release_capture, tooltip_proc, window_proc,
    },
};

impl DibSurface {
    fn new(width: i32, height: i32) -> Self {
        let screen = unsafe { GetDC(None) };
        let buffer = Self::compatible(screen, width, height);
        unsafe { ReleaseDC(None, screen) };
        buffer.expect("create color memory DC")
    }
}

#[test]
fn placement_prefers_caret_then_uia_then_weasel_fallback_then_window() {
    let work = rect(0, 20, 1000, 820);
    let target = rect(100, 60, 900, 700);
    let control = rect(190, 200, 710, 520);
    let caret = rect(450, 380, 451, 397);
    assert_eq!(precise_input(None, Some(control), 96), None);
    assert_eq!(precise_input(None, Some(caret), 96), Some(caret));
    let scaled_line = rect(450, 380, 451, 450);
    assert_eq!(precise_input(None, Some(scaled_line), 96), None);
    assert_eq!(
        precise_input(None, Some(scaled_line), 144),
        Some(scaled_line)
    );
    let zone = rect(200, 202, 320, 280);
    let place =
        |c, u, w| default_placement(target, placement_anchor(c, u, w), work, (340, 90), 8, 110);
    assert_eq!(
        place(Some(caret), Some(control), Some(zone)),
        rect(450, 282, 790, 372)
    );
    assert_eq!(
        place(None, Some(control), Some(zone)),
        rect(190, 102, 530, 192)
    );
    assert_eq!(placement_anchor(None, None, Some(zone)), Some(zone));
    assert_eq!(place(Some(caret), None, None), rect(450, 282, 790, 372));
    assert_eq!(place(None, None, None), rect(330, 500, 670, 590));
    let top = rect(200, 40, 320, 75);
    assert_eq!(place(None, Some(top), None), rect(200, 83, 540, 173));
}

#[test]
fn weasel_zone_reserves_typing_line_and_docks_left_then_above_then_below() {
    let fallback = WeaselFallback {
        target_window: (1, 2),
        offset_left: 400,
        offset_top: 300,
        width: 220,
        height: 48,
    };
    let target = rect(100, 60, 900, 700);
    let work = rect(0, 20, 1000, 820);
    for (dpi, clearance) in [(96, 48), (144, 72)] {
        let zone = fallback.protected_zone_in(target, dpi);
        assert_eq!(zone, rect(500, 360 - clearance, 720, 408));
        let size = (scaled(280, dpi), scaled(90, dpi));
        let gap = scaled(8, dpi);
        let left = fallback_left_placement(zone, work, size, gap);
        assert_eq!((left.right, left.top), (zone.left - gap, zone.top));
        assert_eq!(overlap_area(left, zone), 0);

        let narrow = rect(300, 20, 1000, 820);
        let above = fallback_left_placement(zone, narrow, size, gap);
        assert_eq!(above.bottom, zone.top - gap);
        assert_eq!(fallback.rect_in(target).top - above.bottom, scaled(56, dpi));
        assert_eq!(overlap_area(above, zone), 0);

        let near_top = rect(300, zone.top, 1000, 820);
        let below = fallback_left_placement(zone, near_top, size, gap);
        assert_eq!(below.top, zone.bottom + gap);
        assert_eq!(overlap_area(below, zone), 0);
    }
}

#[test]
fn weasel_left_budget_wraps_card_at_screen_edge() {
    let dc = DibSurface::new(1000, 550);
    let view = view_with_body(&"这是一段需要在微信输入框左侧折行的译文。".repeat(3));
    let work = rect(-1600, 0, 0, 900);
    for dpi in [96, 144] {
        let gap = scaled(8, dpi);
        let zone_at = |space| rect(work.left + space + gap, 550, -600, 700);
        let min_width = scaled(MIN_CARD_WIDTH, dpi);
        assert_eq!(fallback_max_width(zone_at(min_width - 1), work, dpi), 1600);
        assert_eq!(fallback_max_width(zone_at(min_width), work, dpi), min_width);

        let left_space = scaled(305, dpi);
        let zone = zone_at(left_space);
        let budget = fallback_max_width(zone, work, dpi);
        assert_eq!(budget, left_space);
        let card = measure_card(dc.dc, &view, budget, 900, dpi);
        assert!(card.stacked && card.width <= left_space);
        let bar = fallback_left_placement(zone, work, (card.width, card.height), gap);
        assert!(bar.left >= work.left);
        assert_eq!(bar.right, zone.left - gap);
    }
}

#[test]
fn weasel_avoidance_never_pushes_left_dock_back_into_typing_zone() {
    let work = rect(0, 0, 960, 200);
    let zone = rect(308, 60, 540, 148);
    let bar = fallback_left_placement(zone, work, (300, 100), 8);
    let popup = rect(0, 0, 300, 200);
    let moved = avoid_obstacles(bar, &[popup], Some(zone), work, 8);
    assert_eq!(overlap_area(moved, zone), 0);
    assert_eq!(overlap_area(moved, popup), 0);

    // With no free side, even a completely blocked dock must not cover the line.
    let narrow = rect(0, 0, 600, 200);
    let moved = avoid_obstacles(bar, &[popup], Some(zone), narrow, 8);
    assert_eq!(overlap_area(moved, zone), 0);
}

#[test]
fn candidate_avoidance_tries_above_below_and_both_sides() {
    let work = rect(0, 0, 800, 400);
    let bar = rect(300, 100, 500, 180);
    let avoid = |obstacle| avoid_obstacles(bar, &[obstacle], None, work, 8);
    assert_eq!(avoid(rect(500, 100, 600, 180)), bar);
    assert_eq!(avoid(rect(380, 160, 470, 200)), rect(300, 72, 500, 152));
    assert_eq!(avoid(rect(380, 40, 470, 140)), rect(300, 148, 500, 228));
    assert_eq!(avoid(rect(380, 0, 470, 390)), rect(172, 100, 372, 180));
    assert_eq!(avoid(rect(0, 0, 470, 390)), rect(478, 100, 678, 180));
    assert_eq!(
        avoid_obstacles(rect(-10, -10, 190, 70), &[work], None, work, 8),
        rect(0, 0, 200, 80)
    );
}

#[test]
fn pinned_position_clamps_on_negative_coordinates_and_after_monitor_removal() {
    let secondary = rect(-1920, -300, 0, 740);
    let size = (340, 92);
    assert_eq!(
        clamp_position((-1800, -200), size, secondary),
        rect(-1800, -200, -1460, -108)
    );
    assert_eq!(
        clamp_position((i32::MAX, i32::MIN), size, secondary),
        rect(-340, -300, 0, -208)
    );
    let remaining = rect(0, 0, 1920, 1040);
    assert_eq!(
        clamp_position((-1800, -200), size, remaining),
        rect(0, 0, 340, 92)
    );
    let tiny = rect(10, 20, 170, 70);
    assert_eq!(clamp_position((400, 500), size, tiny), tiny);
}

fn mock_local_target(server: &Server) -> VerifiedLocalTarget {
    let url = format!("http://{}/v1", server.server_addr());
    VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &url,
        "qwen3.5-9b",
        "test-builtin-gen-1",
        "test-token",
        32_768,
        1,
    )
    .expect("verified mock loopback target")
}

fn test_coordinator(config: GuiConfig) -> (TranslateCoordinator, Receiver<Action>) {
    let (actions, queued) = mpsc::channel();
    let shared = Arc::new(Shared {
        config: Arc::new(Mutex::new(config)),
        pause: Arc::default(),
        compile_coordinator: Mutex::new(None),
        data_dir: Mutex::new(None),
        test_target: Mutex::new(None),
        test_translation_target: Mutex::new(None),
        commit_tx: mpsc::channel().0,
        deduper: Default::default(),
        sources: Default::default(),
        blocked_processes: Vec::new(),
        adapters_path: None,
        theme_data_dir: Mutex::new(None),
        theme_registry: Mutex::new(None),
        hud_window: AtomicUsize::new(0),
        hud_dirty: false.into(),
        state: Default::default(),
        wake: Default::default(),
        actions,
        action_agent: Mutex::new(None),
        stopped: false.into(),
        injecting: false.into(),
        reset_composer: Mutex::default(),
    });
    let bar = TranslateCoordinator {
        shared,
        window: 0,
        hud: None,
        workers: vec![],
    };
    (bar, queued)
}

#[test]
fn symbol_prefixed_edit_clears_ready_translation_and_cannot_intercept_or_send() {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    let (bar, queued) = test_coordinator(config);
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.on_draft_changed(window, &context, &input("你好"), None);
    assert!(bar.should_intercept_enter(window, &context, "你好"));
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .status = Translation::Ready("Hello".into());
    bar.on_draft_changed(window, &context, &input("@你好"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(!bar.should_intercept_enter(window, &context, "@你好"));
    bar.request_send_translation(window, context, "/recall".into(), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(matches!(queued.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

fn pause_fixture() -> (
    TranslateCoordinator,
    Receiver<Action>,
    WindowKey,
    RimeContext,
) {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    let (bar, actions) = test_coordinator(config);
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "fixture".into(),
        window_title: String::new(),
        peer_name: Some("甲".into()),
    };
    bar.on_draft_changed(window, &context, &input("你好"), None);
    (bar, actions, window, context)
}

#[test]
fn dialog_pause_survives_return_to_peer_and_leaves_other_dialogs_active() {
    let (bar, actions, window, context) = pause_fixture();
    let generation = {
        let mut state = bar.shared.state.lock().unwrap();
        let draft = state.draft.as_mut().unwrap();
        draft.target.control = draft.target.control.wrapping_add(1);
        draft.generation
    };
    bar.shared
        .pause_translation(generation, PauseOption::ThisDialog);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    let other = RimeContext {
        peer_name: Some("乙".into()),
        ..context.clone()
    };
    bar.on_draft_changed(window, &other, &input("其他对话"), None);
    assert!(bar.should_intercept_enter(window, &other, "其他对话"));
    assert!(bar.shared.state.lock().unwrap().draft.is_some());
    let other_window = (window.0, window.1.wrapping_add(1));
    let other_app = RimeContext {
        process_id: other_window.1,
        app: "other".into(),
        ..context.clone()
    };
    bar.on_draft_changed(other_window, &other_app, &input("其他应用"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_some());

    bar.on_draft_changed(window, &context, &input("再次输入"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(!bar.should_intercept_enter(window, &context, "再次输入"));
    bar.request_send_translation(window, context.clone(), "再次输入".into(), None);
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(actions.try_recv().is_err());
    assert_eq!(
        bar.shared
            .pause
            .lock()
            .unwrap()
            .snapshot()
            .muted_dialog_count,
        1
    );
    bar.shared.pause.lock().unwrap().resume_all();
    bar.on_draft_changed(window, &context, &input("已恢复"), None);
    assert!(bar.should_intercept_enter(window, &context, "已恢复"));
}

#[test]
fn pause_scope_matches_controls_without_peers_and_evicts_in_fifo_order() {
    let scope = |window_id, control_id| TranslatePauseScope {
        window_id,
        process_id: 2,
        control_id,
        app: "fixture".into(),
        peer_name: None,
    };
    let context = RimeContext {
        window_id: 1,
        process_id: 2,
        app: "fixture".into(),
        window_title: String::new(),
        peer_name: None,
    };
    assert!(scope(1, 0).matches((1, 2), 3, &context));
    let mut pause = TranslatePauseState::default();
    pause.mute_scope(scope(1, 3));
    pause.mute_scope(scope(1, 3));
    assert_eq!(pause.snapshot().muted_dialog_count, 1);
    assert!(pause.is_paused_for((1, 2), 0, &context));
    assert!(pause.is_paused_for((1, 2), 3, &context));
    assert!(!pause.is_paused_for((1, 2), 4, &context));
    assert!(!pause.is_paused_for((2, 2), 3, &context));
    let named = RimeContext {
        peer_name: Some("甲".into()),
        ..context.clone()
    };
    assert!(!pause.is_paused_for((1, 2), 0, &named));
    for id in 2..=65 {
        pause.mute_scope(scope(id, 3));
    }
    assert_eq!(pause.snapshot().muted_dialog_count, 64);
    assert!(!pause.is_paused_for((1, 2), 3, &context));
    assert!(pause.is_paused_for((2, 2), 3, &context));
    pause.mute_scope(scope(2, 0));
    assert_eq!(pause.snapshot().muted_dialog_count, 64);
    assert!(pause.is_paused_for((2, 2), 4, &context));
}

#[test]
fn session_pause_blocks_all_drafts_until_resume_and_keeps_enabled_setting() {
    let (bar, actions, window, context) = pause_fixture();
    let generation = bar.shared.state.lock().unwrap().generation;
    bar.shared
        .pause_translation(generation.wrapping_add(1), PauseOption::UntilRestart);
    assert!(!bar.shared.pause.lock().unwrap().snapshot().session_paused);
    bar.shared
        .pause_translation(generation, PauseOption::UntilRestart);
    assert!(bar.shared.pause.lock().unwrap().snapshot().session_paused);
    assert!(bar.shared.config.lock().unwrap().translate.enabled);
    let other = RimeContext {
        peer_name: None,
        ..context
    };
    bar.on_draft_changed(window, &other, &input("另一段"), None);
    assert!(!bar.should_intercept_enter(window, &other, "另一段"));
    bar.request_send_translation(window, other.clone(), "另一段".into(), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(actions.try_recv().is_err());
    bar.shared.pause.lock().unwrap().resume_all();
    assert_eq!(
        bar.shared.pause.lock().unwrap().snapshot(),
        TranslatePauseSnapshot::default()
    );
    bar.on_draft_changed(window, &other, &input("恢复"), None);
    assert!(bar.should_intercept_enter(window, &other, "恢复"));
    assert!(bar.shared.state.lock().unwrap().draft.is_some());
}

#[test]
fn permanent_pause_notifies_enabled_change_and_only_applies_to_live_generation() -> Result<()> {
    let (mut bar, actions, window, context) = pause_fixture();
    let (tx, rx) = mpsc::channel();
    let shared = Arc::clone(&bar.shared);
    bar.workers.push(thread::spawn(move || {
        action_loop(
            &shared,
            0,
            actions,
            ActionCallbacks {
                on_enabled_change: Some(Arc::new(move |enabled| tx.send(enabled).unwrap())),
                ..Default::default()
            },
        )
    }));
    let generation = bar.shared.state.lock().unwrap().generation;
    bar.shared.dismiss(generation);
    bar.shared
        .pause_translation(generation, PauseOption::Permanent);
    assert!(bar.shared.config.lock().unwrap().translate.enabled);
    bar.on_clear();
    bar.on_draft_changed(window, &context, &input("你好"), None);
    let generation = bar.shared.state.lock().unwrap().generation;
    bar.shared
        .pause_translation(generation, PauseOption::Permanent);
    assert!(!rx.recv_timeout(Duration::from_secs(5))?);
    assert!(!bar.shared.config.lock().unwrap().translate.enabled);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    bar.shared.pause.lock().unwrap().resume_all();
    assert!(!bar.should_intercept_enter(window, &context, "你好"));
    Ok(())
}

#[test]
fn temporary_position_belongs_to_the_input_session() {
    let config = GuiConfig::default();
    let mut target = FocusTarget {
        window: (1, 2),
        control: 3,
        anchor: None,
        anchor_window: None,
    };
    let mut context = RimeContext {
        window_id: 1,
        process_id: 2,
        app: "editor.exe".into(),
        window_title: "Editor".into(),
        peer_name: None,
    };
    let mut state = State::default();
    state.set_draft(target, context.clone(), &input("你"), &config);
    let first = state.generation;
    let position = Some((-100, 50));
    state.temporary_position = position;
    target.anchor = Some(AnchorRect {
        left: 100,
        top: 200,
        right: 101,
        bottom: 220,
    });
    state.set_draft(target, context.clone(), &input("你好"), &config);
    assert_ne!(state.generation, first);
    assert_eq!(state.draft.as_ref().unwrap().session, first);
    assert_eq!(state.temporary_position, position);

    target.control += 1;
    state.set_draft(target, context.clone(), &input("新输入框"), &config);
    assert_eq!(state.temporary_position, None);
    state.temporary_position = position;
    context.peer_name = Some("新会话".into());
    state.set_draft(target, context.clone(), &input("新会话"), &config);
    assert_eq!(state.temporary_position, None);
    state.temporary_position = position;
    state.clear_draft();
    state.set_draft(target, context, &input("重新输入"), &config);
    assert_eq!(state.temporary_position, None);
}

fn input(text: &str) -> TranslatePayload {
    TranslatePayload::current_line(text, Some(text.to_owned()), false)
}

fn view_with_body(text: &str) -> View {
    View {
        generation: 1,
        session: 1,
        target: FocusTarget {
            window: (0, 0),
            control: 0,
            anchor: None,
            anchor_window: None,
        },
        pinned_position: None,
        temporary_position: None,
        status_kind: StatusKind::Ready,
        status_label: "实时翻译".into(),
        direction: "中→英".into(),
        body: text.into(),
        original_cjk_chars: 0,
        original_other_chars: 0,
        original_has_newline: false,
        mode: TranslateEnterMode::Original,
        think_supported: true,
        think_enabled: false,
        send_enabled: true,
        main_button: Button::Send,
        full_cached: false,
        sending: false,
        scope_label: "",
        selection: false,
        multiline: false,
        cloud_provider_label: None,
    }
}

fn measured_panel(dc: HDC, text: &str, dpi: u32) -> Panel {
    let view = view_with_body(text);
    let metrics = measure_card(dc, &view, 1600, 1200, dpi);
    Panel {
        metrics,
        dpi,
        rect: Some(rect(0, 0, metrics.width, metrics.height)),
        view: Some(view),
        ..Default::default()
    }
}

#[test]
fn card_fits_text_dpi_scrollbar_and_work_area() {
    let dc = DibSurface::new(1000, 550);
    for dpi in [96, 120, 144, 192] {
        let px = |v| scaled(v, dpi);
        let measure = |text: &str, w, h| measure_card(dc.dc, &view_with_body(text), w, h, dpi);
        let short = measured_panel(dc.dc, "Hi", dpi);
        assert_eq!(short.metrics, measure("", 1600, 1200));
        assert_eq!(
            (short.metrics.width, short.metrics.height),
            (px(280), px(38))
        );
        assert!(!short.metrics.stacked && !short.metrics.scrollable);
        let bar = short.layout().unwrap();
        assert_eq!(bar.body.left, bar.status.right + px(STATUS_GAP));
        assert_eq!(bar.body.right + px(DIVIDER_GAP), bar.divider.left);
        assert_eq!(bar.divider.right + px(DIVIDER_GAP), bar.think.left);
        assert_eq!(bar.divider.bottom - bar.divider.top, px(16));

        let text = "这是一条长度适中的译文";
        let natural = measure(text, 1600, 1200);
        assert!(short.metrics.width < natural.width && natural.width < px(520));
        assert!(!measure(text, natural.width, 1200).stacked);
        assert!(measure(text, natural.width - 1, 1200).stacked);

        let three = measured_panel(dc.dc, "第一行\r\n第二行\n第三行", dpi);
        assert!(three.metrics.stacked && !three.metrics.scrollable);
        assert_eq!(three.metrics.content_height, 3 * three.metrics.line_height);
        let card = three.layout().unwrap();
        assert_eq!(
            (card.body.left, card.body.right),
            (px(PAD_X), px(520) - px(PAD_X))
        );
        assert_eq!(card.body.bottom + px(PAD_Y), card.divider.top);
        assert_eq!(
            card.bounds.bottom - card.divider.bottom,
            px(ACTION_ROW_HEIGHT)
        );
        assert!(card.scrollbar.is_none());
        assert!(card.status.right > card.status.left + px(STATUS_W));

        let long = measured_panel(dc.dc, &"这是一段会换行的长译文。".repeat(180), dpi);
        assert!(long.metrics.stacked && long.metrics.scrollable);
        assert!(measure(&"W".repeat(1200), 1600, 1200).scrollable);
        assert_eq!(
            (long.metrics.width, long.metrics.height),
            (px(520), px(148))
        );
        let layout = long.layout().unwrap();
        assert_eq!(layout.body.top, px(PAD_Y));
        assert_eq!(
            long.metrics.visible_body_height,
            layout.body.bottom - layout.body.top
        );
        let track = layout.scrollbar.unwrap();
        assert_eq!(track.right - track.left, px(SCROLLBAR_W));
        assert_eq!(layout.body.right + px(4), track.left);
        assert_eq!(track.right, layout.bounds.right - px(PAD_X));
        assert_eq!(layout.status.top, layout.think.top);

        assert_eq!(
            bar.toolbar_pod.top,
            bar.bounds.bottom - bar.toolbar_pod.bottom
        );
        assert_eq!(
            bar.toolbar_pod.top,
            bar.bounds.right - bar.toolbar_pod.right
        );
        assert_eq!(bar.toolbar_pod.top, px(POD_MARGIN));
        assert_eq!(
            layout.toolbar_pod.top - layout.divider.bottom,
            layout.bounds.bottom - layout.toolbar_pod.bottom
        );
        assert_eq!(
            layout.bounds.bottom - layout.toolbar_pod.bottom,
            layout.bounds.right - layout.toolbar_pod.right
        );
        assert_eq!(
            layout.bounds.bottom - layout.toolbar_pod.bottom,
            px(POD_MARGIN)
        );

        for layout in [&bar, &layout] {
            assert_eq!(
                layout.close.right - layout.think.left,
                toolbar_width(dpi, false)
            );
            assert_eq!(
                layout.close.right + px(POD_MARGIN) + px(POD_PAD),
                layout.bounds.right
            );
            let icons = [
                layout.think,
                layout.mode,
                layout.pin,
                layout.send,
                layout.pause,
                layout.close,
            ];
            for (index, button) in BUTTONS.into_iter().enumerate() {
                let r = layout.target_rect(HoverTarget::Button(button));
                assert_eq!(r, icons[index]);
                assert_eq!(r.right - r.left, px(ICON_SIZE));
                if index > 0 {
                    assert_eq!(
                        r.left - icons[index - 1].right,
                        px(if button == Button::Send {
                            PRIMARY_GAP
                        } else {
                            ICON_GAP
                        })
                    );
                }
            }
        }
        let _font = Font::select(dc.dc, px(14));
        let mut area = layout.body;
        assert_eq!(
            draw_text(
                dc.dc,
                &long.view.as_ref().unwrap().body,
                &mut area,
                BODY_FLAGS | DT_CALCRECT
            ),
            long.metrics.content_height
        );
        let small = measure("缩小工作区", 165, 30);
        assert_eq!((small.width, small.height), (165, 30));
    }
}

#[test]
fn wheel_accumulates_and_stream_updates_preserve_scroll_until_generation_changes() {
    let dc = DibSurface::new(460, 120);
    let mut panel = measured_panel(dc.dc, &"多行文本\n".repeat(40), 96);
    let step = (panel.metrics.line_height * 2).max(28);
    assert!(panel.wheel(-30));
    assert!(panel.scroll_y > 0 && panel.scroll_y < step);
    assert!(panel.wheel(-60));
    assert!(panel.wheel(-30));
    assert_eq!(panel.scroll_y, step);
    assert!(panel.wheel(-240));
    assert_eq!(panel.scroll_y, 3 * step);
    assert!(panel.wheel(120));
    assert_eq!(panel.scroll_y, 2 * step);
    assert!(panel.scroll_by(i32::MAX));
    assert_eq!(panel.scroll_y, panel.max_scroll());
    panel.metrics = measure_card(
        dc.dc,
        &view_with_body(&"短一些\n".repeat(12)),
        1600,
        1200,
        96,
    );
    panel.sync_scroll(1);
    assert_eq!(panel.scroll_y, panel.max_scroll());
    panel.metrics = measure_card(
        dc.dc,
        &view_with_body(&"继续追加\n".repeat(100)),
        1600,
        1200,
        96,
    );
    let offset = panel.scroll_y;
    panel.sync_scroll(1);
    assert_eq!(panel.scroll_y, offset);
    panel.wheel(-35);
    panel.scroll_drag = Some(ScrollDrag { offset: 2 });
    panel.sync_scroll(2);
    assert_eq!((panel.scroll_y, panel.wheel_accum), (0, 0));
    assert!(panel.scroll_drag.is_none());
}

#[test]
fn scrollbar_click_and_drag_reach_both_ends_without_moving_bar() {
    let dc = DibSurface::new(460, 120);
    let mut panel = measured_panel(dc.dc, &"翻译行\n".repeat(100), 96);
    let layout = panel.layout().unwrap();
    let track = layout.scrollbar.unwrap();
    let thumb = layout.scrollbar_thumb.unwrap();
    assert_eq!(thumb.bottom - thumb.top, 16);
    assert!(!panel.start_scroll_drag(POINT {
        x: track.left - 4,
        y: thumb.top
    }));
    assert!(panel.start_scroll_drag(POINT {
        x: track.left - 3,
        y: thumb.top + 2
    }));
    assert!(!panel.drag_scroll_to(thumb.top + 2));
    assert!(panel.drag_scroll_to(track.bottom + 20));
    assert_eq!(panel.scroll_y, panel.max_scroll());
    assert_eq!(
        panel.layout().unwrap().scrollbar_thumb.unwrap().bottom,
        track.bottom
    );
    assert!(panel.drag_scroll_to(track.top - 20));
    assert_eq!(panel.scroll_y, 0);
    panel.scroll_drag = None;
    let mid = (track.top + track.bottom) / 2;
    assert!(panel.start_scroll_drag(POINT {
        x: track.right + 2,
        y: mid
    }));
    let thumb = panel.layout().unwrap().scrollbar_thumb.unwrap();
    assert!(((thumb.top + thumb.bottom) / 2 - mid).abs() <= 1);
    assert!(panel.scroll_drag.is_some() && panel.drag.is_none() && panel.pressed.is_none());
}

#[test]
fn dib_renders_distinct_button_states_and_keeps_actions_fixed_while_scrolling() {
    let dc = DibSurface::new(520, 148);
    let pixels = |r: RECT| {
        (r.top..r.bottom)
            .flat_map(|y| (r.left..r.right).map(move |x| unsafe { GetPixel(dc.dc, x, y) }))
            .collect::<Vec<_>>()
    };
    for palette in [
        ThemePalette::LIGHT,
        ThemePalette::DARK,
        ThemePalette::high_contrast(
            rgb(0, 0, 0),
            rgb(255, 255, 255),
            rgb(255, 255, 0),
            rgb(0, 0, 0),
            rgb(190, 190, 190),
        ),
    ] {
        let mut panel = measured_panel(
            dc.dc,
            &format!("开头\n{}结尾", "流式追加的一行\n".repeat(24)),
            96,
        );
        let layout = panel.layout().unwrap();
        panel.paint_buffered(dc.dc, palette, true);
        let status = pixels(layout.status);
        assert!(status.contains(&palette.status_ready));
        for button in BUTTONS {
            let target = HoverTarget::Button(button);
            let area = layout.target_rect(target);
            let point = POINT {
                x: (area.left + area.right) / 2,
                y: (area.top + area.bottom) / 2,
            };
            assert_eq!(panel.hover_at(point), Some(target));
            assert!(panel.press_at(point).is_some());
            let normal = pixels(area);
            panel.hovered = Some(target);
            panel.paint_buffered(dc.dc, palette, true);
            let hover = pixels(area);
            assert_ne!(hover, normal, "{button:?}");
            panel.pressed = panel.press_at(point);
            panel.paint_buffered(dc.dc, palette, true);
            assert_ne!(pixels(area), hover, "{button:?}");
            panel.pressed = None;
            panel.hovered = None;
            panel.paint_buffered(dc.dc, palette, true);
        }
        let body = pixels(layout.body);
        let toolbar = rect(
            layout.think.left,
            layout.think.top,
            layout.close.right,
            layout.close.bottom,
        );
        let toolbar_pixels = pixels(toolbar);
        assert!(panel.scroll_by(i32::MAX));
        panel.paint_buffered(dc.dc, palette, true);
        assert_ne!(pixels(layout.body), body);
        assert_eq!(pixels(layout.status), status);
        assert_eq!(pixels(toolbar), toolbar_pixels);

        let off = pixels(layout.think);
        assert!(off.contains(&palette.pod_bg) && off.contains(&palette.pod_btn_fg));
        panel.view.as_mut().unwrap().think_enabled = true;
        panel.paint_buffered(dc.dc, palette, true);
        let on = pixels(layout.think);
        assert_ne!(on, off);
        assert!(on.contains(&palette.think_on_bg) && on.contains(&palette.think_on_fg));
        let view = panel.view.as_mut().unwrap();
        view.think_supported = false;
        view.think_enabled = false;
        panel.paint_buffered(dc.dc, palette, true);
        let disabled = pixels(layout.think);
        assert_ne!(disabled, off);
        assert_ne!(disabled, on);
        assert!(
            disabled.contains(&palette.pod_bg) && disabled.contains(&palette.pod_btn_disabled_text)
        );
    }
}

#[test]
fn scrolling_fades_only_edges_with_more_text_and_leaves_the_thumb_track_clear() {
    let p = ThemePalette::DARK;
    let mut raw = DibSurface::new(520, 148);
    let mut painted = DibSurface::new(520, 148);
    let mut panel = measured_panel(raw.dc, &"密集的译文 Mixed text 0123456789\n".repeat(24), 96);
    for offset in [0, panel.metrics.line_height / 2, panel.max_scroll()] {
        panel.scroll_y = offset;
        let layout = panel.layout().unwrap();
        raw.pixels_mut().fill(bgra(p.surface));
        panel.draw_labels(raw.dc, panel.view.as_ref().unwrap(), &layout, p, None);
        let _ = unsafe { GdiFlush() };
        panel.paint(&mut painted, &layout, p, true);
        let body = layout.body;
        let mut changed = [false; 2];
        let original = raw.pixels_mut();
        let frame = painted.pixels_mut();
        for y in body.top..body.bottom {
            let top = y - body.top;
            let bottom = body.bottom - 1 - y;
            let distance = if top < FADE_H && offset > 0 {
                Some(top)
            } else if bottom < FADE_H && offset < panel.max_scroll() {
                Some(bottom)
            } else {
                None
            };
            for x in body.left..body.right {
                let i = (y * 520 + x) as usize;
                let ink = original[i] | 0xff00_0000;
                let expected = distance.map_or(ink, |d| {
                    blend(
                        ink,
                        bgra(p.surface),
                        (FADE_H - 1 - d) as f32 / (FADE_H - 1) as f32,
                    )
                });
                assert_eq!(frame[i], expected, "offset={offset}, x={x}, y={y}");
                if frame[i] != ink {
                    changed[usize::from(bottom < top)] = true;
                }
            }
        }
        assert_eq!(changed, [offset > 0, offset < panel.max_scroll()]);
        let track = layout.scrollbar.unwrap();
        let thumb = layout.scrollbar_thumb.unwrap();
        let x = (track.left + track.right) / 2;
        for y in track.top..track.bottom {
            if !(thumb.top..thumb.bottom).contains(&y) {
                assert_eq!(frame[(y * 520 + x) as usize], bgra(p.surface));
            }
        }
        let point = POINT {
            x,
            y: (thumb.top + thumb.bottom) / 2,
        };
        let i = (point.y * 520 + x) as usize;
        assert_eq!(frame[i], bgra(p.scroll_thumb));
        panel.hovered = panel.hover_at(point);
        assert_eq!(panel.hovered, Some(HoverTarget::Scrollbar));
        panel.paint(&mut painted, &layout, p, true);
        assert_eq!(painted.pixels_mut()[i], bgra(p.scroll_thumb_hover));
        panel.hovered = None;
        assert!(panel.start_scroll_drag(point));
        panel.paint(&mut painted, &layout, p, true);
        assert_eq!(painted.pixels_mut()[i], bgra(p.scroll_thumb_hover));
        panel.scroll_drag = None;
    }
}

#[test]
fn status_pixels_native_border_and_active_icons_follow_the_view() {
    let mut surface = DibSurface::new(520, 148);
    let mut panel = measured_panel(surface.dc, "Sample", 96);
    let layout = panel.layout().unwrap();
    let sample = |s: &DibSurface, x, y| unsafe { GetPixel(s.dc, x, y) };
    for p in [ThemePalette::LIGHT, ThemePalette::DARK] {
        let x = layout.status.left + STATUS_W / 2;
        let y = (layout.status.top + layout.status.bottom) / 2;
        for (kind, dot, halo) in [
            (StatusKind::Ready, p.status_ready, false),
            (StatusKind::Loading, p.status_loading, true),
            (StatusKind::Thinking, p.status_thinking, true),
            (StatusKind::Failed, p.status_error, false),
        ] {
            panel.view.as_mut().unwrap().status_kind = kind;
            panel.paint(&mut surface, &layout, p, true);
            assert_eq!(sample(&surface, x, y), dot);
            assert_eq!(sample(&surface, x + 4, y) != p.surface, halo);
            let edge = sample(&surface, x + 3, y);
            assert!(edge != dot && edge != p.surface);
            assert_eq!(surface.pixels_mut()[0], 0);
            assert_eq!(sample(&surface, layout.bounds.right / 2, 0), p.border);
        }
        let view = panel.view.as_mut().unwrap();
        view.mode = TranslateEnterMode::Translation;
        view.pinned_position = Some((0, 0));
        view.send_enabled = false;
        panel.paint(&mut surface, &layout, p, false);
        assert_eq!(surface.pixels_mut()[0], 0);
        assert_eq!(sample(&surface, layout.bounds.right / 2, 0), p.border);
        for area in [layout.mode, layout.pin] {
            assert_eq!(
                sample(&surface, area.left + 4, area.top + 4),
                p.active_tint_bg
            );
        }
        assert_eq!(
            sample(&surface, layout.send.left + 4, layout.send.top + 4),
            p.pod_bg
        );
        assert!(
            panel
                .press_at(POINT {
                    x: layout.send.left + 4,
                    y: layout.send.top + 4
                })
                .is_none()
        );
    }
}

#[test]
fn palette_text_contrast_includes_every_button_state() {
    let black = rgb(0, 0, 0);
    let white = rgb(255, 255, 255);
    let mut palettes = vec![
        ThemePalette::LIGHT,
        ThemePalette::DARK,
        ThemePalette::high_contrast(black, white, rgb(255, 255, 0), black, rgb(80, 80, 80)),
        ThemePalette::high_contrast(white, black, rgb(0, 0, 110), white, rgb(200, 200, 200)),
    ];
    for def in crate::theme::builtin_themes() {
        palettes.push(ThemePalette::from_hud_rgb(&def.hud_light));
        palettes.push(ThemePalette::from_hud_rgb(&def.hud_dark));
    }
    for p in palettes {
        assert!(contrast(p.text_primary, p.surface) >= 4.5);
        for bg in [p.accent, p.accent_hover, p.accent_pressed] {
            assert!(contrast(p.on_accent, bg) >= 4.5);
        }
        for (fg, bg) in [
            (p.text_muted, p.surface),
            (p.pod_btn_fg, p.pod_bg),
            (p.pod_btn_fg, p.pod_btn_hover),
            (p.pod_btn_fg, p.pod_btn_pressed),
            (p.pod_btn_hover_fg, p.pod_btn_hover),
            (p.pod_btn_hover_fg, p.pod_btn_pressed),
            (p.pod_btn_disabled_text, p.pod_bg),
            (p.think_on_fg, p.think_on_bg),
            (p.think_on_fg, p.think_on_hover),
            (p.active_tint_fg, p.active_tint_bg),
            (p.active_tint_fg, p.active_tint_hover),
            (p.close_hover_fg, p.close_hover_bg),
            (p.status_ready, p.surface),
            (p.status_loading, p.surface),
            (p.status_thinking, p.surface),
        ] {
            assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
        }
        assert!(contrast(p.status_error, p.surface) >= 4.5);
    }
}

#[test]
fn painting_restores_gdi_selections_and_releases_the_back_buffer() {
    // Process-wide GDI counts need isolation from the concurrent window and clipboard tests.
    const ISOLATED: &str = "TYPERIARY_GDI_RESOURCE_TEST_CHILD";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use windows::Win32::System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources};
    let count = || unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
    let mut surface = DibSurface::new(520, 148);
    let dc = surface.dc;
    let originals = || {
        [OBJ_PEN, OBJ_BRUSH, OBJ_FONT, OBJ_BITMAP].map(|kind| unsafe { GetCurrentObject(dc, kind) })
    };
    let before = originals();
    let panel = measured_panel(dc, &"测试\n".repeat(40), 96);
    let layout = panel.layout().unwrap();
    panel.paint_buffered(dc, ThemePalette::DARK, true);
    let _ = unsafe { GdiFlush() };
    let baseline = count();
    assert!(baseline > 0);
    for _ in 0..16 {
        panel.paint(&mut surface, &layout, ThemePalette::LIGHT, false);
        panel.paint_buffered(dc, ThemePalette::DARK, true);
        assert_eq!(originals(), before);
    }
    let _ = unsafe { GdiFlush() };
    assert_eq!(count(), baseline);
    let bitmap = surface.bitmap;
    drop(surface);
    let _ = unsafe { GdiFlush() };
    let mut info = BITMAP::default();
    assert_eq!(
        unsafe {
            GetObjectW(
                bitmap.into(),
                size_of::<BITMAP>() as i32,
                Some((&raw mut info).cast()),
            )
        },
        0
    );
    assert!(unsafe { GetCurrentObject(dc, OBJ_BITMAP) }.is_invalid());
}

#[test]
fn scoped_footer_uses_the_same_separator_as_the_status_tooltip() {
    let mut view = view_with_body("Hello");
    view.scope_label = "选区";
    view.status_label = "就绪".into();
    assert_eq!(view.footer_label(), "选区 · 中→英");
    assert!(tooltip_for(&view, HoverTarget::Status).starts_with("选区 · 就绪 · 中→英"));

    view.status_kind = StatusKind::Loading;
    view.status_label = "翻译中…".into();
    assert_eq!(view.footer_label(), "选区 · 翻译中…");
    assert!(tooltip_for(&view, HoverTarget::Status).starts_with(&view.footer_label()));
}

#[test]
fn scoped_actions_split_at_the_middle_and_route_each_half() {
    let (bar, actions, window, context) = pause_fixture();
    let mode = TranslateEnterMode::Translation;
    let dc = DibSurface::new(640, 300);
    let mut payload = TranslatePayload {
        kind: TranslateScopeKind::EditableSelection,
        text: "第一行".into(),
        full_text: Some("第一行\n第二行".into()),
        multiline: true,
    };
    bar.on_draft_changed(window, &context, &payload, None);
    let waiting = bar.shared.view().unwrap();
    let tip = |view: &View, button| tooltip_for(view, HoverTarget::Button(button));
    assert!(waiting.split_send());
    assert!(!waiting.button_enabled(Button::SendSelection));
    assert!(waiting.button_enabled(Button::SendAll));
    assert_eq!(
        tip(&waiting, Button::SendSelection),
        "发送选中译文（等待译文就绪）"
    );
    assert_eq!(tip(&waiting, Button::SendAll), "发送全部译文");
    {
        let config = bar.shared.config.lock().unwrap();
        let mut state = bar.shared.state.lock().unwrap();
        state.cache.insert(
            config.translate.target,
            provider_tag(&config, false),
            "第一行\n第二行".into(),
            "First\nSecond".into(),
        );
        state.draft.as_mut().unwrap().status = Translation::Ready("First".into());
    }
    let view = bar.shared.view().unwrap();
    assert_eq!(tip(&view, Button::SendSelection), "替换选中内容为译文");
    assert_eq!(
        tip(&view, Button::SendAll),
        "发送全部译文（已就绪，不重翻）"
    );
    for dpi in [96, 120, 144, 192] {
        let metrics = measure_card(dc.dc, &view, 1600, 900, dpi);
        let panel = Panel {
            metrics,
            dpi,
            view: Some(view.clone()),
            rect: Some(rect(0, 0, metrics.width, metrics.height)),
            ..Default::default()
        };
        let layout = panel.layout().unwrap();
        assert_eq!(layout.send.right - layout.send.left, scaled(24, dpi));
        assert_eq!(
            layout.send_all.right - layout.send_all.left,
            scaled(24, dpi)
        );
        assert_eq!(layout.send.right, layout.send_all.left);
        for (x, button) in [
            (layout.send.right - 1, Button::SendSelection),
            (layout.send_all.left, Button::SendAll),
        ] {
            let point = POINT {
                x,
                y: layout.send.top,
            };
            assert_eq!(panel.press_at(point), Some((view.generation, button, mode)));
        }
    }
    for (button, kind) in [
        (Button::SendSelection, SendKind::Selection),
        (Button::SendAll, SendKind::All),
    ] {
        bar.shared.press_send(view.generation, button, mode);
        assert!(
            matches!(actions.try_recv().unwrap(), Action::Send(g, k) if g == view.generation && k == kind)
        );
        bar.shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .unwrap()
            .sending = None;
    }

    payload.full_text = Some(payload.text.clone());
    bar.on_draft_changed(window, &context, &payload, None);
    let view = bar.shared.view().unwrap();
    assert_eq!(view.main_button, Button::Send);
    assert!(!view.split_send());
    payload.full_text = None;
    bar.on_draft_changed(window, &context, &payload, None);
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .status = Translation::Ready("First".into());
    let view = bar.shared.view().unwrap();
    assert_eq!(view.main_button, Button::Copy);
    assert!(!view.split_send());
    assert!(!view.button_enabled(Button::Mode));
    assert_eq!(tip(&view, Button::Mode), "当前范围仅支持预览与复制");
    assert_eq!(tip(&view, Button::Copy), "复制译文");
    bar.shared.press_send(view.generation, Button::Copy, mode);
    assert!(matches!(
        actions.try_recv().unwrap(),
        Action::Send(_, SendKind::Copy)
    ));
}

#[test]
fn send_scope_controls_keys_memory_and_enter_interception() {
    assert_eq!(SendKind::Selection.paste_keys(), &[(VK_V, true, 0)]);
    assert_eq!(
        SendKind::All.paste_keys(),
        &[(VK_A, true, 35), (VK_V, true, 60), (VK_RETURN, false, 0)]
    );
    assert!(SendKind::Copy.paste_keys().is_empty());
    assert!(!SendKind::Copy.records_commit());
    assert!(!SendKind::Selection.records_commit());
    assert!(SendKind::All.records_commit());

    let (bar, actions, window, context) = pause_fixture();
    let full = "第一行\n第二行";
    for (kind, original, intercept) in [
        (TranslateScopeKind::ReadOnlySelection, None, false),
        (
            TranslateScopeKind::EditableSelection,
            Some(full.into()),
            false,
        ),
        (TranslateScopeKind::EditableCurrentLine, None, false),
        (
            TranslateScopeKind::EditableCurrentLine,
            Some(full.into()),
            true,
        ),
        (
            TranslateScopeKind::EditableCurrentLine,
            Some("中".repeat(1366)),
            false,
        ),
        (
            TranslateScopeKind::EditableCurrentLine,
            Some("正文\n".repeat(21)),
            false,
        ),
    ] {
        let payload = TranslatePayload {
            kind,
            text: "第二行".into(),
            full_text: original,
            multiline: true,
        };
        bar.on_draft_changed(window, &context, &payload, None);
        assert_eq!(
            bar.should_intercept_enter(window, &context, full),
            intercept
        );
        assert!(!bar.should_intercept_enter((u64::MAX, 123), &context, full));
    }
    let payload = TranslatePayload::current_line("第二行", Some(full.into()), true);
    bar.on_draft_changed(window, &context, &payload, None);
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .status = Translation::Ready("Second".into());
    assert_eq!(bar.shared.view().unwrap().scope_label, "当前行");
    bar.request_send_translation(window, context.clone(), full.into(), None);
    assert!(matches!(
        actions.try_recv().unwrap(),
        Action::Send(_, SendKind::Automatic)
    ));
    bar.shared.config.lock().unwrap().translate.enter_mode = TranslateEnterMode::Original;
    assert!(!bar.should_intercept_enter(window, &context, full));
    bar.shared.config.lock().unwrap().translate.enabled = false;
    assert!(!bar.should_intercept_enter(window, &context, full));
}

#[test]
fn full_send_cache_hits_skip_http_and_selection_cancel_restores_cached_line() -> Result<()> {
    let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
    let local_target = mock_local_target(&backend);
    let mut config = GuiConfig::default();
    config.translate.think = true;
    let (_, _, window, context) = pause_fixture();
    let full = "第一行\n第二行";
    let payload = TranslatePayload {
        kind: TranslateScopeKind::EditableSelection,
        text: "第一行".into(),
        full_text: Some(full.into()),
        multiline: true,
    };
    let target = FocusTarget::capture(window, None);
    let mut state = State::default();
    state.set_draft(target, context.clone(), &payload, &config);
    let lang = config.translate.target;
    let tag = provider_tag(&config, false);
    state
        .cache
        .insert(lang, tag, "第一行".into(), "First".into());
    state
        .cache
        .insert(lang, tag, "第二行".into(), "Second".into());
    for (expected, whole) in [("First\nSecond", false), ("Whole", true)] {
        if whole {
            state.cache.insert(lang, tag, full.into(), "Whole".into());
        }
        let cached = state
            .draft
            .as_ref()
            .unwrap()
            .cached_full(&state.cache, &config);
        assert_eq!(
            resolve_send_translation(cached, &local_target, lang, true, full, |_| {
                panic!("a full cache hit must not call the model or cache a new result")
            })?,
            expected
        );
    }
    let restored = TranslatePayload::current_line("第二行", Some(full.into()), true);
    state.set_draft(target, context, &restored, &config);
    assert!(
        matches!(&state.draft.as_ref().unwrap().status, Translation::Ready(text) if text == "Second")
    );
    assert!(backend.recv_timeout(Duration::from_millis(80))?.is_none());
    Ok(())
}

#[test]
fn send_hit_testing_follows_the_draft_state() {
    let dc = DibSurface::new(400, 240);
    let mut panel = measured_panel(dc.dc, "Hello", 96);
    let target = panel.view.as_ref().unwrap().target;
    let mut config = GuiConfig::default();
    let mut state = State::default();
    state.set_draft(
        target,
        RimeContext {
            window_id: 1,
            process_id: 1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        },
        &input("你好"),
        &config,
    );
    let draft = state.draft.as_mut().unwrap();
    let send = panel.layout().unwrap().send;
    let point = POINT {
        x: send.left + 10,
        y: send.top + 10,
    };
    for mode in [
        TranslateEnterMode::Original,
        TranslateEnterMode::Translation,
    ] {
        config.translate.enter_mode = mode;
        for status in [
            Translation::Debouncing,
            Translation::Thinking,
            Translation::Translating("H".into()),
            Translation::Failed("翻译失败".into()),
            Translation::Ready("Hello".into()),
        ] {
            let enabled =
                mode == TranslateEnterMode::Translation || matches!(status, Translation::Ready(_));
            draft.status = status;
            let view = View::from_draft(draft, &config, None);
            panel.view = Some(view);
            assert_eq!(panel.press_at(point).is_some(), enabled);
        }
    }
    config.translate.pinned_position = Some((10, 20));
    draft.sending = Some(SendKind::Original);
    let view = View::from_draft(draft, &config, None);
    panel.view = Some(view);
    assert!(panel.press_at(point).is_none());
}

#[test]
fn tooltips_describe_every_status_and_action() {
    let mut view = view_with_body("");
    assert!(view.body.is_empty());
    let tip = |v: &View, button| tooltip_for(v, HoverTarget::Button(button));
    assert_eq!(
        tooltip_for(&view, HoverTarget::Status),
        "实时翻译 · 中→英 · 思考：关（按住空白处拖动位置）"
    );
    assert_eq!(tip(&view, Button::Send), "发送译文（当前回车发送原文）");
    view.send_enabled = false;
    assert_eq!(tip(&view, Button::Send), "发送译文（等待译文就绪）");
    assert_eq!(
        tip(&view, Button::Mode),
        "回车默认：发送原文（点击切换为发送译文）"
    );
    assert_eq!(
        tip(&view, Button::Pin),
        "钉住当前位置（拖动空白处可临时移动）"
    );
    view.pinned_position = Some((0, 0));
    view.mode = TranslateEnterMode::Translation;
    assert_eq!(tip(&view, Button::Send), "发送原文（当前回车发送译文）");
    assert_eq!(
        tip(&view, Button::Mode),
        "回车默认：发送译文（点击切换为发送原文）"
    );
    assert_eq!(
        tip(&view, Button::Pin),
        "已钉住位置（点击恢复自动跟随输入框）"
    );
    assert_eq!(
        tip(&view, Button::Pause),
        "暂停或停用实时翻译（点击选择范围）"
    );
    assert_eq!(tip(&view, Button::Close), "隐藏本次翻译条");
}

#[test]
fn think_icon_hit_and_tooltips_follow_the_effective_provider() {
    let dc = DibSurface::new(460, 120);
    let mut panel = measured_panel(dc.dc, "Hi", 96);
    let area = panel.layout().unwrap().think;
    let point = POINT {
        x: area.left + 11,
        y: area.top + 11,
    };
    let target = HoverTarget::Button(Button::Think);
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    let mut state = State::default();
    state.set_draft(
        panel.view.as_ref().unwrap().target,
        RimeContext {
            window_id: 1,
            process_id: 1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        },
        &input("你好"),
        &config,
    );
    for (main, ext_url, ext_model, last_local, enabled, supported, status, tip) in [
        (
            BackendMode::BuiltinLocal,
            "",
            "",
            None,
            false,
            true,
            "关",
            "思考模式：关闭（点击开启）",
        ),
        (
            BackendMode::ExternalLocal,
            "http://127.0.0.1:8080/v1",
            "strata-9b",
            None,
            true,
            true,
            "开",
            "思考模式：开启（点击关闭）",
        ),
        (
            BackendMode::RemoteApi,
            "",
            "",
            Some(LastLocalTarget::Builtin {
                preset: BuiltinPreset::Qwen35_9B,
            }),
            true,
            true,
            "开",
            "思考模式：开启（点击关闭）",
        ),
        (
            BackendMode::RemoteApi,
            "",
            "",
            None,
            true,
            false,
            "需本机模型",
            "思考模式：需先选择已验证的本机模型",
        ),
    ] {
        config.mode = main;
        config.external_local.base_url = ext_url.into();
        config.external_local.model = ext_model.into();
        config.last_local_target = last_local;
        config.translate.think = enabled;
        let view = View::from_draft(state.draft.as_ref().unwrap(), &config, None);
        assert_eq!(
            (view.think_supported, view.think_enabled),
            (supported, supported && enabled)
        );
        assert_eq!(tooltip_for(&view, target), tip);
        assert!(tooltip_for(&view, HoverTarget::Status).contains(&format!("思考：{status}（")));
        panel.view = Some(view);
        assert_eq!(panel.hover_at(point), Some(target));
        assert_eq!(
            panel.press_at(point).map(|(_, b, _)| b),
            supported.then_some(Button::Think)
        );
    }
}

fn sse_content(chunk: &str, finish: Option<&str>) -> String {
    let mut choice = serde_json::json!({"delta": {"content": chunk}});
    if let Some(reason) = finish {
        choice["finish_reason"] = serde_json::json!(reason);
    }
    let frame = serde_json::json!({"choices": [choice]});
    if finish.is_some() {
        format!("data: {frame}\n\ndata: [DONE]\n")
    } else {
        format!("data: {frame}\n\n")
    }
}

fn sse_response(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_header(tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap())
}

struct RefinementFixture {
    bar: TranslateCoordinator,
    actions: Receiver<Action>,
    backend: Server,
    window: WindowKey,
    context: RimeContext,
}

impl RefinementFixture {
    fn new(delay: u64) -> Result<Self> {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.think = true;
        config.translate.think_delay_ms = delay;
        config.translate.debounce_ms = 0;
        let (mut bar, actions) = test_coordinator(config);
        *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
        let window = foreground_window();
        let context = RimeContext {
            window_id: window.0,
            process_id: window.1,
            app: "test".into(),
            window_title: String::new(),
            peer_name: None,
        };
        bar.on_draft_changed(window, &context, &input("你好"), None);
        let shared = bar.shared.clone();
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        Ok(Self {
            bar,
            actions,
            backend,
            window,
            context,
        })
    }

    fn fast_reply(&self) -> Result<()> {
        receive_chat(&self.backend, "你好", None)?
            .respond(sse_response(sse_content("Hello", Some("stop"))))?;
        Ok(())
    }

    fn thinking_stream(&self) -> Result<Box<dyn Write + Send>> {
        let mut writer = receive_chat(&self.backend, "你好", Some("Hello"))?.into_writer();
        writer.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )?;
        writer.write_all(sse_content("<notes>tone", None).as_bytes())?;
        writer.flush()?;
        Ok(writer)
    }

    fn view(&self, label: &str, text: &str) -> Result<View> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(view) = self.bar.shared.view()
                && view.status_label == label
                && view.display_text() == text
            {
                return Ok(view);
            }
            ensure!(Instant::now() < until, "missing translation state {label}");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn receive_chat(backend: &Server, original: &str, draft: Option<&str>) -> Result<Request> {
    let mut chat = backend
        .recv_timeout(Duration::from_secs(5))?
        .context("missing /v1/chat/completions request")?;
    assert_eq!(chat.url(), "/v1/chat/completions");
    let body: serde_json::Value = serde_json::from_reader(chat.as_reader())?;
    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
    assert_eq!(body["max_tokens"], if draft.is_some() { 1024 } else { 256 });
    let user = if let Some(draft) = draft {
        format!("<source>\n{original}\n</source>\n\n<draft>\n{draft}\n</draft>")
    } else {
        format!("<source>\n{original}\n</source>")
    };
    assert_eq!(body["messages"][1]["content"], user);
    Ok(chat)
}

#[test]
fn fast_translation_stays_visible_until_refinement_streams_and_is_cached() -> Result<()> {
    let f = RefinementFixture::new(5000)?;
    f.fast_reply()?;
    let waiting = f.view("待精翻", "Hello")?;
    assert_eq!(waiting.status_kind, StatusKind::Ready);
    assert_eq!(waiting.footer_label(), "待精翻");
    assert!(waiting.send_enabled);
    let edited = f
        .bar
        .shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_ref()
        .unwrap()
        .edited_at
        .unwrap();
    f.bar.shared.config.lock().unwrap().translate.think_delay_ms = 200;
    assert_eq!(f.view("待精翻", "Hello")?.generation, waiting.generation);
    let mut stream = f.thinking_stream()?;
    assert!(edited.elapsed() >= Duration::from_millis(200));
    let thinking = f.view("思考精翻中…", "Hello")?;
    assert_eq!(thinking.status_kind, StatusKind::Thinking);
    assert!(thinking.send_enabled);
    stream.write_all(sse_content("</notes>\n<translation>Good", None).as_bytes())?;
    stream.flush()?;
    assert_eq!(
        f.view("精翻中…", "Good")?.status_kind,
        StatusKind::Streaming
    );
    stream.write_all(sse_content(" morning!</translation>extra", Some("stop")).as_bytes())?;
    stream.flush()?;
    f.view("就绪", "Good morning!")?;
    f.bar
        .on_draft_changed(f.window, &f.context, &input("你好"), None);
    assert_ne!(
        f.view("就绪", "Good morning!")?.generation,
        waiting.generation
    );
    assert!(f.backend.try_recv()?.is_none());
    Ok(())
}

#[test]
fn editing_while_thinking_disconnects_and_starts_a_new_fast_request() -> Result<()> {
    let f = RefinementFixture::new(200)?;
    f.fast_reply()?;
    let mut old_stream = f.thinking_stream()?;
    f.view("思考精翻中…", "Hello")?;
    f.bar
        .on_draft_changed(f.window, &f.context, &input("再见"), None);
    // The new draft must start while the old response still has no final frame.
    let new_chat = receive_chat(&f.backend, "再见", None)?;
    let until = Instant::now() + Duration::from_secs(2);
    while old_stream
        .write_all(sse_content("more", None).as_bytes())
        .and_then(|_| old_stream.flush())
        .is_ok()
    {
        ensure!(Instant::now() < until, "old /v1 stream is still connected");
        thread::sleep(Duration::from_millis(5));
    }
    new_chat.respond(sse_response(sse_content("Goodbye", Some("stop"))))?;
    f.view("待精翻", "Goodbye")?;
    Ok(())
}

#[test]
fn truncated_refinement_falls_back_to_the_complete_fast_translation() -> Result<()> {
    let f = RefinementFixture::new(200)?;
    f.fast_reply()?;
    receive_chat(&f.backend, "你好", Some("Hello"))?
        .respond(sse_response(sse_content("Good mor", Some("length"))))?;
    let view = f.view("就绪", "Hello")?;
    assert_eq!(view.status_kind, StatusKind::Ready);
    assert!(view.send_enabled);
    Ok(())
}

#[test]
fn composing_freezes_active_translation_and_refinement_without_clearing_ready() {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    let (bar, _) = test_coordinator(config.clone());
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "fixture".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.on_draft_changed(window, &context, &input("你好"), None);
    {
        let mut state = bar.shared.state.lock().unwrap();
        state.draft.as_mut().unwrap().status = Translation::Translating("Hel".into());
        assert!(state.set_composing(true));
        assert!(!state.set_composing(true));
        assert!(matches!(
            state.draft.as_ref().unwrap().status,
            Translation::Debouncing
        ));
        let past = Instant::now() - Duration::from_secs(5);
        state.draft.as_mut().unwrap().edited_at = Some(past);
        assert!(state.set_composing(false));
        assert!(state.draft.as_ref().unwrap().edited_at.unwrap() > past);

        state.draft.as_mut().unwrap().status = Translation::Refining {
            base: "Hello".into(),
            phase: RefinePhase::Thinking,
        };
        assert!(state.set_composing(true));
        match &state.draft.as_ref().unwrap().status {
            Translation::Refining { base, phase } => {
                assert_eq!(base, "Hello");
                assert!(matches!(phase, RefinePhase::Waiting));
            }
            other => panic!("unexpected status: {:?}", other.sendable_text()),
        }
        assert!(state.set_composing(false));

        state.draft.as_mut().unwrap().status = Translation::Ready("Hello".into());
        assert!(state.set_composing(true));
        assert_eq!(
            state.draft.as_ref().unwrap().status.sendable_text(),
            Some("Hello")
        );
        assert!(state.set_composing(false));
    }
}

#[test]
fn composing_prevents_translation_requests_until_selection_completes() -> Result<()> {
    let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.think = true;
    config.translate.think_delay_ms = 5000;
    config.translate.debounce_ms = 0;
    let (mut bar, _actions) = test_coordinator(config);
    *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.set_composing(true);
    bar.on_draft_changed(window, &context, &input("你好"), None);
    let shared = bar.shared.clone();
    bar.workers
        .push(thread::spawn(move || translation_loop(&shared)));
    thread::sleep(Duration::from_millis(120));
    assert!(backend.try_recv()?.is_none());

    bar.set_composing(false);
    receive_chat(&backend, "你好", None)?
        .respond(sse_response(sse_content("Hello", Some("stop"))))?;
    let until = Instant::now() + Duration::from_secs(5);
    while !bar
        .shared
        .view()
        .is_some_and(|v| v.status_label == "待精翻" && v.display_text() == "Hello")
    {
        ensure!(Instant::now() < until, "missing 待精翻 state");
        thread::sleep(Duration::from_millis(5));
    }

    // Re-enter composing BEFORE lowering think_delay_ms so refinement is guaranteed parked.
    bar.set_composing(true);
    bar.shared.config.lock().unwrap().translate.think_delay_ms = 120;
    bar.shared.wake.notify_one();
    thread::sleep(Duration::from_millis(200));
    assert!(backend.try_recv()?.is_none());

    bar.set_composing(false);
    receive_chat(&backend, "你好", Some("Hello"))?
        .respond(sse_response(sse_content("Good morning!", Some("stop"))))?;
    let until = Instant::now() + Duration::from_secs(5);
    while !bar
        .shared
        .view()
        .is_some_and(|v| v.status_label == "就绪" && v.display_text() == "Good morning!")
    {
        ensure!(Instant::now() < until, "missing 就绪 state");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn sending_during_refinement_queues_the_complete_base_for_either_send_path() -> Result<()> {
    for mode in [
        TranslateEnterMode::Original,
        TranslateEnterMode::Translation,
    ] {
        let f = RefinementFixture::new(200)?;
        f.fast_reply()?;
        let mut stream = f.thinking_stream()?;
        stream.write_all(sse_content("</notes><translation>Good mor", None).as_bytes())?;
        stream.flush()?;
        let view = f.view("精翻中…", "Good mor")?;
        f.bar.shared.config.lock().unwrap().translate.enter_mode = mode;
        let expected = if mode == TranslateEnterMode::Original {
            f.bar.shared.alternate(view.generation, mode);
            SendKind::Translation
        } else {
            f.bar
                .request_send_translation(f.window, f.context.clone(), "你好".into(), None);
            SendKind::Automatic
        };
        assert!(
            matches!(f.actions.try_recv()?, Action::Send(g, kind) if g == view.generation && kind == expected)
        );
        let state = f.bar.shared.state.lock().unwrap();
        assert!(state.active_request.is_none());
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.sending == Some(expected));
        assert_eq!(draft.status.sendable_text(), Some("Hello"));
    }
    Ok(())
}

#[test]
fn pending_enter_sends_the_fast_result_without_starting_refinement() -> Result<()> {
    let f = RefinementFixture::new(200)?;
    let fast = receive_chat(&f.backend, "你好", None)?;
    f.bar.shared.config.lock().unwrap().translate.enter_mode = TranslateEnterMode::Translation;
    f.bar
        .request_send_translation(f.window, f.context.clone(), "你好".into(), None);
    fast.respond(sse_response(sse_content("Hello", Some("stop"))))?;
    assert!(matches!(
        f.actions.recv_timeout(Duration::from_secs(3))?,
        Action::Send(_, SendKind::Automatic)
    ));
    let state = f.bar.shared.state.lock().unwrap();
    assert!(
        matches!(&state.draft.as_ref().unwrap().status, Translation::Ready(text) if text == "Hello")
    );
    Ok(())
}

#[test]
fn think_toggle_notifies_and_retranslates_the_same_draft() -> Result<()> {
    let backend = Server::http("127.0.0.1:0").map_err(|e| anyhow!("{e}"))?;
    let mut config = GuiConfig::default();
    config.mode = BackendMode::RemoteApi;
    config.translate.enabled = true;
    config.translate.debounce_ms = 0;
    let (mut bar, actions) = test_coordinator(config);
    *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.on_draft_changed(window, &context, &input("你好"), None);
    let generation = || bar.shared.state.lock().unwrap().generation;
    bar.shared.toggle_think(generation());
    assert!(!bar.shared.config.lock().unwrap().translate.think);
    assert!(matches!(actions.try_recv(), Err(mpsc::TryRecvError::Empty)));
    {
        let mut config = bar.shared.config.lock().unwrap();
        config.mode = BackendMode::BuiltinLocal;
    }
    bar.on_draft_changed(window, &context, &input("你好"), None);
    let shared = Arc::clone(&bar.shared);
    bar.workers
        .push(thread::spawn(move || translation_loop(&shared)));
    let (changed, changes) = mpsc::channel();
    let shared = Arc::clone(&bar.shared);
    bar.workers.push(thread::spawn(move || {
        action_loop(
            &shared,
            0,
            actions,
            ActionCallbacks {
                on_think_change: Some(Arc::new(move |v| changed.send(v).unwrap())),
                ..Default::default()
            },
        )
    }));
    let timeout = Duration::from_secs(5);
    for (index, enabled) in [false, true, false].into_iter().enumerate() {
        if index != 0 {
            bar.shared.config.lock().unwrap().translate.debounce_ms = 60_000;
            let old = generation();
            bar.shared.toggle_think(old);
            bar.shared.toggle_think(old); // stale button-up
            assert_eq!(changes.recv_timeout(timeout)?, enabled);
            assert!(changes.try_recv().is_err());
        }
        let chat = receive_chat(&backend, "你好", enabled.then_some("Hello 0"))?;
        let reply = format!("Hello {index}");
        chat.respond(sse_response(sse_content(&reply, Some("stop"))))?;
        let until = Instant::now() + timeout;
        loop {
            if bar
                .shared
                .view()
                .is_some_and(|v| v.status_kind == StatusKind::Ready && v.display_text() == reply)
            {
                break;
            }
            ensure!(Instant::now() < until, "expected the new translation");
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

#[test]
fn avoidance_scores_all_windows_then_input_before_travel() {
    let work = rect(0, 0, 800, 400);
    let bar = rect(300, 150, 500, 210);
    let obstacles = [rect(280, 170, 510, 230), rect(300, 95, 500, 150)];
    let input = rect(260, 235, 550, 310);
    let moved = avoid_obstacles(bar, &obstacles, Some(input), work, 10);
    for r in obstacles {
        assert_eq!(overlap_area(moved, r), 0);
    }
    assert_eq!(overlap_area(moved, input), 0);
    assert_eq!(moved, rect(300, 25, 500, 85));
    let blocked = [work, rect(0, 0, 600, 400)];
    assert_eq!(
        avoid_obstacles(bar, &blocked, None, work, 10),
        rect(600, 150, 800, 210)
    );
}

#[test]
fn weasel_fallback_tracks_window_relative_band_and_ignores_status_popups() {
    let target_a = rect(100, 60, 1000, 800);
    let status = WeaselWindow {
        hwnd: hwnd(1),
        rect: rect(120, 120, 149, 140),
    };
    let main = WeaselWindow {
        hwnd: hwnd(2),
        rect: rect(360, 680, 560, 720),
    };
    let shifted = WeaselWindow {
        hwnd: hwnd(2),
        rect: rect(510, 688, 720, 728),
    };
    let jumped = WeaselWindow {
        hwnd: hwnd(2),
        rect: rect(220, 120, 420, 160),
    };
    let mut slot = None;

    // Status indicator alone never seeds fallback placement.
    assert_eq!(
        WeaselFallback::observe(&mut slot, &[status], (1, 2), target_a, 96),
        Some(hwnd(1))
    );
    assert!(slot.is_none());

    // Main candidate popup seeds window-relative coordinates and stays horizontal-stable.
    assert_eq!(
        WeaselFallback::observe(&mut slot, &[status, main], (1, 2), target_a, 96),
        Some(hwnd(2))
    );
    let seeded = slot.unwrap().rect_in(target_a);
    assert_eq!(seeded, rect(360, 680, 560, 720));

    assert_eq!(
        WeaselFallback::observe(&mut slot, &[shifted], (1, 2), target_a, 96),
        Some(hwnd(2))
    );
    assert_eq!(slot.unwrap().rect_in(target_a).left, 360);
    assert_eq!(slot.unwrap().rect_in(target_a).top, 680);

    // Moving the target window shifts the remembered fallback rect with it.
    let moved_target = rect(250, 160, 1150, 900);
    assert_eq!(
        slot.unwrap().rect_in(moved_target),
        rect(510, 780, 720, 820)
    );

    // A new message starts farther left and slightly higher, even within 16 DIP.
    let line_start = WeaselWindow {
        hwnd: hwnd(2),
        rect: rect(310, 672, 470, 720),
    };
    WeaselFallback::observe(&mut slot, &[line_start], (1, 2), target_a, 96);
    assert_eq!(slot.unwrap().rect_in(target_a), rect(310, 672, 520, 720));

    // Wrapping down exactly 64 DIP stays in the same band and keeps both maxima.
    let wrapped = WeaselWindow {
        hwnd: hwnd(2),
        rect: rect(450, 736, 640, 776),
    };
    WeaselFallback::observe(&mut slot, &[wrapped], (1, 2), target_a, 96);
    assert_eq!(slot.unwrap().rect_in(target_a), rect(310, 672, 520, 720));

    // Large vertical jump (e.g., search box) re-anchors; switching windows clears it.
    WeaselFallback::observe(&mut slot, &[jumped], (1, 2), target_a, 96);
    assert_eq!(slot.unwrap().rect_in(target_a), rect(220, 120, 420, 160));

    assert_eq!(
        WeaselFallback::observe(&mut slot, &[], (3, 4), target_a, 96),
        None
    );
    assert!(slot.is_none());
}

#[test]
fn native_candidate_windows_are_filtered_and_stream_resize_preserves_z_order() -> Result<()> {
    let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
    unsafe extern "system" fn candidate_proc(
        window: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        unsafe { DefWindowProcW(window, msg, wp, lp) }
    }
    let _class = WindowClass::register(instance, w!("Weasel"), Some(candidate_proc))?;
    let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTONEAREST) };
    let work = work_area(monitor).unwrap();
    let (x, y) = (work.left + 10, work.top + 10);
    let popup = |class: PCWSTR, w, h, visible| -> Result<OwnedWindow> {
        let style = if visible {
            WS_POPUP | WS_VISIBLE
        } else {
            WS_POPUP
        };
        Ok(OwnedWindow(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class,
                PCWSTR::null(),
                style,
                x,
                y,
                w,
                h,
                None,
                None,
                Some(instance),
                None,
            )?
        }))
    };
    let main = popup(w!("Weasel"), 174, 55, true)?;
    let status = popup(w!("Weasel"), 29, 20, true)?;
    let hidden = popup(w!("Weasel"), 180, 80, false)?;
    let tiny = popup(w!("Weasel"), 19, 15, true)?;
    let bar = popup(w!("STATIC"), 20, 20, false)?;
    let ours = |w: &WeaselWindow| [main.0, status.0, hidden.0, tiny.0].contains(&w.hwnd);
    let windows: Vec<_> = weasel_candidate_windows(work)
        .into_iter()
        .filter(ours)
        .collect();
    assert_eq!(windows.len(), 2);
    assert!(windows.iter().any(|w| w.hwnd == status.0));
    let primary = WeaselFallback::observe(&mut None, &windows, (1, 2), work, 96);
    assert_eq!(primary, Some(main.0));
    let outside = rect(x + 260, y + 200, x + 500, y + 400);
    assert!(weasel_candidate_windows(outside).iter().all(|w| !ours(w)));

    // Ignore unrelated desktop windows; compare only the relative Z-order of this pair.
    let is_above = |a, b| {
        let mut next = unsafe { GetWindow(b, GW_HWNDPREV) };
        while let Ok(window) = next {
            if window == a {
                return true;
            }
            next = unsafe { GetWindow(window, GW_HWNDPREV) };
        }
        false
    };
    position_window(bar.0, outside, primary, true)?;
    assert!(unsafe { IsWindowVisible(bar.0) }.as_bool());
    assert!(is_above(main.0, bar.0));
    position_window(bar.0, outside, Some(status.0), false)?;
    assert!(is_above(status.0, bar.0));
    let resized = rect(
        outside.left,
        outside.top,
        outside.right + 20,
        outside.bottom - 40,
    );
    position_window(bar.0, resized, None, false)?;
    assert!(is_above(status.0, bar.0));
    Ok(())
}

#[test]
fn hud_uses_nonactivating_styles_and_shuts_down() -> Result<()> {
    let config = Arc::new(Mutex::new(GuiConfig::default()));
    let (commit, receive) = mpsc::channel();
    let bar = TranslateCoordinator::new(
        config,
        Arc::default(),
        commit,
        Arc::default(),
        RimeContextSources::default(),
        None,
        None,
        None,
        None,
    )?;
    let window = hwnd(bar.window);
    let styles = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32);
    assert!(styles.contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED));
    assert_eq!(
        unsafe { SendMessageW(window, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) }.0,
        MA_NOACTIVATE as isize,
    );
    assert_eq!(
        unsafe { SendMessageW(window, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0))) }.0,
        HTCLIENT as isize,
    );
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut windows = [HWND::default(); 2];
    unsafe extern "system" fn find_popups(window: HWND, param: LPARAM) -> BOOL {
        let mut name = [0; 64];
        let len = unsafe { GetClassNameW(window, &mut name) };
        let windows = unsafe { &mut *(param.0 as *mut [HWND; 2]) };
        for (slot, class) in windows.iter_mut().zip([TOOLTIP_CLASS, MENU_CLASS]) {
            if &name[..len as usize] == unsafe { class.as_wide() } {
                *slot = window;
            }
        }
        BOOL(1)
    }
    let _ = unsafe {
        EnumThreadWindows(
            thread,
            Some(find_popups),
            LPARAM((&raw mut windows) as isize),
        )
    };
    let [tip, menu] = windows;
    assert!(!menu.is_invalid());
    let menu_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(menu, GWL_EXSTYLE) } as u32);
    assert!(
        menu_style.contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED)
    );
    assert_eq!(
        unsafe { SendMessageW(menu, WM_MOUSEACTIVATE, None, None) }.0,
        MA_NOACTIVATE as isize
    );
    assert_eq!(
        unsafe { SendMessageW(menu, WM_NCHITTEST, None, None) }.0,
        HTCLIENT as isize
    );
    assert!(!tip.is_invalid());
    let tip_style = WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(tip, GWL_EXSTYLE) } as u32);
    assert!(
        tip_style.contains(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT)
    );
    assert_eq!(
        unsafe { SendMessageW(tip, WM_MOUSEACTIVATE, None, None) }.0,
        MA_NOACTIVATE as isize
    );
    assert_eq!(
        unsafe { SendMessageW(tip, WM_NCHITTEST, None, None) }.0,
        HTTRANSPARENT as isize
    );
    check_tooltip_interaction(bar.shared.clone())?;
    drop(bar);
    assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
    assert!(!unsafe { IsWindow(Some(tip)) }.as_bool());
    assert!(!unsafe { IsWindow(Some(menu)) }.as_bool());
    let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
    for class in [CLASS, TOOLTIP_CLASS, MENU_CLASS] {
        assert!(
            unsafe { GetClassInfoW(Some(instance), class, &mut WNDCLASSW::default()) }.is_err()
        );
    }
    assert!(matches!(
        receive.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    Ok(())
}

fn check_tooltip_interaction(shared: Arc<Shared>) -> Result<()> {
    // Exercise mouse messages on this test thread without moving the desktop cursor.
    let hud = Hud::new(shared);
    let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
    let bar_class =
        WindowClass::register(instance, w!("TranslateHudMouseTest"), Some(window_proc))?;
    let tip_class = WindowClass::register(
        instance,
        w!("TranslateTooltipMouseTest"),
        Some(tooltip_proc),
    )?;
    let bar = bar_class.create(&hud, WS_EX_LAYERED)?;
    let tip = tip_class.create(&hud, WS_EX_TRANSPARENT)?;
    hud.tooltip.set(tip.0);
    let mut view = view_with_body(&"测试正文\n".repeat(12));
    view.think_supported = false;
    let work = work_area(unsafe { MonitorFromWindow(bar.0, MONITOR_DEFAULTTONEAREST) }).unwrap();
    view.target.window.0 = bar.0.0 as u64;
    view.pinned_position = Some((work.left, work.top));
    hud.update_view(bar.0, Some(view.clone()));
    let layout = hud.panel.borrow().layout().unwrap();
    let mouse = |msg, r: RECT| {
        let lp = LPARAM((((r.top + 1) << 16) | (r.left + 1)) as isize);
        unsafe { SendMessageW(bar.0, msg, None, Some(lp)) };
    };
    mouse(WM_LBUTTONDOWN, layout.think);
    assert!(!hud.panel.borrow().interacting());
    for area in [layout.body, layout.status, layout.bounds] {
        mouse(WM_LBUTTONDOWN, area);
        assert!(hud.panel.borrow().drag.is_some());
        release_capture(bar.0);
        assert!(!hud.panel.borrow().interacting());
    }
    mouse(WM_MOUSEMOVE, layout.mode);
    assert_eq!(
        hud.panel.borrow().hovered,
        Some(HoverTarget::Button(Button::Mode))
    );
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
    hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
    hud.update_tooltip();
    assert!(unsafe { IsWindowVisible(tip.0) }.as_bool());
    assert!(
        hud.tip.borrow().as_ref().unwrap().bounds.top >= hud.panel.borrow().rect.unwrap().bottom
    );
    mouse(WM_MOUSEMOVE, layout.close);
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
    hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
    hud.update_tooltip();
    assert_eq!(hud.tip.borrow().as_ref().unwrap().text, "隐藏本次翻译条");
    mouse(WM_MOUSEMOVE, layout.body);
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());

    mouse(WM_MOUSEMOVE, layout.pin);
    hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
    hud.update_tooltip();
    unsafe { SendMessageW(bar.0, WM_MOUSELEAVE, None, None) };
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
    mouse(WM_MOUSEMOVE, layout.pin);
    hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
    hud.update_tooltip();
    mouse(WM_LBUTTONDOWN, layout.scrollbar_thumb.unwrap());
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
    assert!(hud.panel.borrow().scroll_drag.is_some());
    assert_eq!(unsafe { GetCapture() }, bar.0);
    hud.update_view(bar.0, None);
    assert!(hud.panel.borrow().scroll_drag.is_none());
    assert_ne!(unsafe { GetCapture() }, bar.0);

    view.pinned_position = Some((work.left, work.top + 120));
    hud.update_view(bar.0, Some(view));
    unsafe {
        SendMessageW(
            bar.0,
            WM_MOUSEWHEEL,
            Some(WPARAM(((-120i16 as u16 as usize) << 16) | 1)),
            None,
        )
    };
    assert!(hud.panel.borrow().scroll_y > 0);
    mouse(WM_MOUSEMOVE, layout.send);
    hud.panel.borrow_mut().hover_since = Some(Instant::now() - TOOLTIP_DELAY);
    hud.update_tooltip();
    assert!(
        hud.tip.borrow().as_ref().unwrap().bounds.bottom
            <= hud.panel.borrow().rect.unwrap().top + layout.send.top
    );
    let _ = unsafe { ShowWindow(bar.0, SW_HIDE) };
    assert!(!unsafe { IsWindowVisible(tip.0) }.as_bool());
    let panel = hud.panel.borrow();
    assert_eq!((panel.scroll_y, panel.wheel_accum), (0, 0));
    assert!(panel.weasel_hwnd.is_none());
    Ok(())
}

#[test]
fn pause_menu_handles_hover_selection_placement_and_draft_changes() -> Result<()> {
    let (model, _actions, window, context) = pause_fixture();
    let hud = Hud::new(model.shared.clone());
    let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
    let bar_class =
        WindowClass::register(instance, w!("TranslatePauseBarTest"), Some(window_proc))?;
    let menu_class =
        WindowClass::register(instance, w!("TranslatePauseMenuTest"), Some(menu_proc))?;
    let bar = bar_class.create(&hud, WS_EX_LAYERED)?;
    let popup = menu_class.create(&hud, WS_EX_LAYERED)?;
    hud.menu_window.set(popup.0);
    let work = work_area(unsafe { MonitorFromWindow(bar.0, MONITOR_DEFAULTTONEAREST) }).unwrap();
    let mut view = view_with_body("Hello");
    view.target.window.0 = bar.0.0 as u64;
    let visible = || unsafe { IsWindowVisible(popup.0) }.as_bool();
    for (index, (option, _)) in MENU_ITEMS.into_iter().enumerate() {
        model.shared.pause.lock().unwrap().resume_all();
        model.on_draft_changed(window, &context, &input("你好"), None);
        view.generation = model.shared.state.lock().unwrap().generation;
        let y = if index == 0 { work.top } else { work.bottom };
        view.pinned_position = Some((work.left, y));
        hud.update_view(bar.0, Some(view.clone()));
        hud.toggle_menu(bar.0);
        assert!(visible());
        let menu = hud.panel.borrow().menu.unwrap();
        let card = hud.panel.borrow().rect.unwrap();
        assert!(menu.bounds.left >= work.left && menu.bounds.right <= work.right);
        if index == 0 {
            assert_eq!(menu.bounds.top, card.bottom);
        } else {
            assert_eq!(menu.bounds.bottom, card.top);
        }
        assert!(menu.hit(POINT { x: 0, y: 0 }).is_none());
        let (_, _, row) = menu.rows().nth(index).unwrap();
        let point = POINT {
            x: row.left + 4,
            y: (row.top + row.bottom) / 2,
        };
        let lp = LPARAM(((point.y << 16) | point.x) as isize);
        unsafe { SendMessageW(popup.0, WM_MOUSEMOVE, None, Some(lp)) };
        let menu = hud.panel.borrow().menu.unwrap();
        assert_eq!(menu.hovered, Some(option));
        let mut surface = DibSurface::new(
            menu.bounds.right - menu.bounds.left,
            menu.bounds.bottom - menu.bounds.top,
        );
        for palette in [ThemePalette::LIGHT, ThemePalette::DARK] {
            menu.paint(&mut surface, palette);
            let color = if option == PauseOption::Permanent {
                palette.close_hover_bg
            } else {
                palette.active_tint_bg
            };
            assert_eq!(surface.pixels_mut()[0], 0);
            assert_eq!(unsafe { GetPixel(surface.dc, point.x, point.y) }, color);
        }
        // Stray WM_LBUTTONUP without prior WM_LBUTTONDOWN on the same item must not activate.
        unsafe { SendMessageW(popup.0, WM_LBUTTONUP, None, Some(lp)) };
        assert!(visible());
        // Matching WM_LBUTTONDOWN + WM_LBUTTONUP on the same item activates cleanly.
        unsafe { SendMessageW(popup.0, WM_LBUTTONDOWN, None, Some(lp)) };
        unsafe { SendMessageW(popup.0, WM_LBUTTONUP, None, Some(lp)) };
        assert!(!visible());
        assert!(hud.panel.borrow().view.is_none());
        let pause = model.shared.pause.lock().unwrap().snapshot();
        assert_eq!(
            pause.muted_dialog_count,
            usize::from(option == PauseOption::ThisDialog)
        );
        assert_eq!(pause.session_paused, option == PauseOption::UntilRestart);
        assert_eq!(
            model.shared.config.lock().unwrap().translate.enabled,
            option != PauseOption::Permanent
        );
    }
    hud.update_view(bar.0, Some(view.clone()));
    hud.toggle_menu(bar.0);
    hud.toggle_menu(bar.0);
    assert!(!visible());
    // Mismatched down on item 0 / up on item 1 must not trigger.
    hud.toggle_menu(bar.0);
    let menu = hud.panel.borrow().menu.unwrap();
    let (_, _, row0) = menu.rows().next().unwrap();
    let (_, _, row1) = menu.rows().nth(1).unwrap();
    let lp0 = LPARAM(((((row0.top + row0.bottom) / 2) << 16) | (row0.left + 4)) as isize);
    let lp1 = LPARAM(((((row1.top + row1.bottom) / 2) << 16) | (row1.left + 4)) as isize);
    unsafe { SendMessageW(popup.0, WM_LBUTTONDOWN, None, Some(lp0)) };
    unsafe { SendMessageW(popup.0, WM_LBUTTONUP, None, Some(lp1)) };
    assert!(visible());
    // Esc dismisses the pause menu.
    unsafe {
        SendMessageW(
            popup.0,
            WM_KEYDOWN,
            Some(WPARAM(VK_ESCAPE.0 as usize)),
            None,
        )
    };
    assert!(!visible());
    // Clicking outside any item row dismisses the pause menu.
    hud.toggle_menu(bar.0);
    unsafe { SendMessageW(popup.0, WM_LBUTTONDOWN, None, Some(LPARAM(0))) };
    assert!(!visible());

    hud.toggle_menu(bar.0);
    view.generation += 1;
    hud.update_view(bar.0, Some(view));
    assert!(!visible());
    hud.toggle_menu(bar.0);
    unsafe { SendMessageW(bar.0, WM_MOUSEWHEEL, None, None) };
    assert!(!visible());
    hud.toggle_menu(bar.0);
    hud.update_view(bar.0, None);
    assert!(!visible());
    Ok(())
}

#[test]
fn status_distinguishes_thinking_streaming_pending_sending_and_error() {
    let config = GuiConfig::default();
    let target = view_with_body("").target;
    let context = RimeContext {
        window_id: 1,
        process_id: 2,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    let mut state = State::default();
    state.set_draft(target, context, &input("你好"), &config);
    let mut draft = state.draft.unwrap();
    let view = |d: &Draft| View::from_draft(d, &config, None);
    assert_eq!(view(&draft).display_text(), "翻译中…");
    let full = "长译文".repeat(2500);
    draft.status = Translation::Thinking;
    assert_eq!(view(&draft).status_label, "思考中…");
    assert_eq!(view(&draft).status_kind, StatusKind::Thinking);
    assert_eq!(view(&draft).display_text(), "思考中…");
    assert!(!view(&draft).send_enabled);
    draft.status = Translation::Translating(full.clone());
    assert_eq!(view(&draft).body, full);
    assert_eq!(view(&draft).status_kind, StatusKind::Streaming);
    draft.pending_auto_send = Some(draft.generation);
    assert!(view(&draft).status_label.ends_with("待发送"));
    assert_eq!(view(&draft).body, full);
    draft.sending = Some(SendKind::Original);
    draft.pending_auto_send = None;
    assert_eq!(view(&draft).status_label, "正在发送原文…");
    assert_eq!(view(&draft).display_text(), "正在发送原文…");
    draft.sending = Some(SendKind::Translation);
    assert_eq!(view(&draft).display_text(), "正在发送译文…");
    draft.send_error = Some("目标输入框已改变".into());
    let failed = view(&draft);
    assert_eq!(failed.status_kind, StatusKind::Failed);
    assert_eq!(failed.body, "目标输入框已改变");
    assert_eq!(failed.status_label, "发送失败");
}

#[test]
fn editing_and_switching_providers_invalidate_pending_sends() -> Result<()> {
    use std::io::Read;
    let backend = std::net::TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", backend.local_addr()?);
    let local_target = VerifiedLocalTarget::from_builtin_lease(
        BuiltinPreset::Qwen35_9B,
        &url,
        "qwen3.5-9b",
        "test-gen-1",
        "tok",
        32_768,
        1,
    )?;
    let mut config = GuiConfig::default();
    config.mode = BackendMode::BuiltinLocal;
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    let target = FocusTarget {
        window: (1, 2),
        control: 3,
        anchor: None,
        anchor_window: None,
    };
    let context = RimeContext {
        window_id: 1,
        process_id: 2,
        app: "editor.exe".to_owned(),
        window_title: "Editor".to_owned(),
        peer_name: None,
    };
    let mut state = State::default();
    state.set_draft(target, context.clone(), &input("你好"), &config);
    let first = state.generation;
    let draft = state.draft.as_mut().unwrap();
    draft.pending_auto_send = Some(first);
    draft.closed = true;
    draft.status = Translation::Translating(String::new());
    let agent = translation_agent_for_target(&local_target, false)?;
    let (request, receive) = DraftRequest::new(agent);
    state.active_request = Some(Arc::clone(&request));
    thread::scope(|scope| -> Result<()> {
        let req_target = &local_target;
        scope.spawn(move || {
            let result = translate_with_agent_draft_and_target(
                &request.agent,
                req_target,
                TranslateTarget::AutoZhEn,
                false,
                "你好",
                None,
                |_| panic!("server has not sent any translation"),
            );
            let _ = request.finished.send(result);
        });
        let (mut waiting, _) = backend.accept()?;
        waiting.set_read_timeout(Some(Duration::from_secs(2)))?;
        assert_eq!(waiting.peek(&mut [0])?, 1);
        state.set_draft(target, context, &input("你好！"), &config);
        // Both the coordinator and the peer see cancellation before any response headers.
        assert!(matches!(
            receive.recv_timeout(Duration::from_secs(2))?,
            Err(StreamError::Cancelled)
        ));
        waiting.read_to_end(&mut Vec::new())?;
        drop(waiting);
        Ok(())
    })?;
    let draft = state.draft.as_mut().unwrap();
    assert_ne!(draft.generation, first);
    assert!(draft.closed);
    assert!(draft.pending_auto_send.is_none());
    draft.pending_auto_send = Some(draft.generation);
    draft.status = Translation::Ready("Hello!".to_owned());
    let edited = draft.generation;
    config = config.updated(ConfigUpdate {
        mode: Some(BackendMode::ExternalLocal),
        external_local: Some(ExternalLocalUpdate {
            base_url: Some("http://127.0.0.1:18080/v1".into()),
            model: Some("strata-9b".into()),
            ..Default::default()
        }),
        ..Default::default()
    })?;
    state.refresh(&config);
    let draft = state.draft.unwrap();
    assert_ne!(draft.generation, edited);
    assert!(draft.pending_auto_send.is_none());
    assert!(matches!(draft.status, Translation::Debouncing));
    Ok(())
}

#[test]
fn translation_cache_clears_when_disabled_or_privacy_lock_activates() {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    let (bar, _) = test_coordinator(config.clone());
    let tag = provider_tag(&config, false);
    {
        let mut state = bar.shared.state.lock().unwrap();
        state.cache.insert(
            TranslateTarget::English,
            tag,
            "早安".into(),
            "Morning".into(),
        );
        assert!(!state.cache.is_empty());
        let mut disabled = config;
        disabled.translate.enabled = false;
        state.refresh(&disabled);
        assert!(state.cache.is_empty());
    }
}

#[test]
fn focus_target_requires_matching_control_when_control_is_nonzero() {
    let window = foreground_window();
    let captured = FocusTarget::capture(window, None);
    assert!(captured.has_focus());
    let anonymous = FocusTarget {
        window,
        control: 0,
        anchor: None,
        anchor_window: None,
    };
    assert!(anonymous.has_focus());
    let mismatched = FocusTarget {
        window,
        control: captured.control.wrapping_add(0x1000).max(1),
        anchor: None,
        anchor_window: None,
    };
    assert!(!mismatched.has_focus());
}

#[test]
fn render_cache_reuses_surface_and_fonts_per_dimensions_and_dpi() {
    let screen = unsafe { GetDC(None) };
    assert!(!screen.is_invalid());
    let mut surfaces = SurfaceCache::default();
    let bmp1 = surfaces.acquire(screen, 320, 48, 96).unwrap().bitmap;
    let bmp2 = surfaces.acquire(screen, 320, 48, 96).unwrap().bitmap;
    assert_eq!(bmp1, bmp2);
    let bmp3 = surfaces.acquire(screen, 320, 48, 144).unwrap().bitmap;
    assert_ne!(bmp1, bmp3);
    let bmp4 = surfaces.acquire(screen, 400, 48, 144).unwrap().bitmap;
    assert_ne!(bmp3, bmp4);
    surfaces.clear();

    let mut fonts = FontCache::default();
    let f1 = fonts.get_handle(14, 96);
    let f2 = fonts.get_handle(14, 96);
    assert_eq!(f1, f2);
    let f3 = fonts.get_handle(14, 144);
    assert_ne!(f1, f3);
    let f4 = fonts.get_handle(11, 96);
    assert_ne!(f1, f4);
    unsafe { ReleaseDC(None, screen) };
}

#[test]
fn timer_mode_stops_when_hidden_and_adapts_while_visible() {
    let (model, _, _, _) = pause_fixture();
    let hud = Hud::new(model.shared.clone());
    assert_eq!(hud.desired_timer_mode(), TimerMode::Stopped);
    {
        let mut panel = hud.panel.borrow_mut();
        panel.rect = Some(rect(0, 0, 300, 38));
        panel.view = Some(view_with_body("Hello"));
    }
    assert_eq!(hud.desired_timer_mode(), TimerMode::Idle);
    hud.panel.borrow_mut().view.as_mut().unwrap().status_kind = StatusKind::Streaming;
    assert_eq!(hud.desired_timer_mode(), TimerMode::Active);
    hud.panel.borrow_mut().view.as_mut().unwrap().status_kind = StatusKind::Thinking;
    assert_eq!(hud.desired_timer_mode(), TimerMode::Active);
    hud.panel.borrow_mut().view.as_mut().unwrap().status_kind = StatusKind::Ready;
    assert_eq!(hud.desired_timer_mode(), TimerMode::Idle);
    hud.panel.borrow_mut().hover_since = Some(Instant::now());
    assert_eq!(hud.desired_timer_mode(), TimerMode::Active);
    hud.panel.borrow_mut().hover_since = None;
    assert_eq!(hud.desired_timer_mode(), TimerMode::Idle);
    hud.panel.borrow_mut().rect = None;
    assert_eq!(hud.desired_timer_mode(), TimerMode::Stopped);
}

#[test]
fn pre_estimation_and_monotonic_width_keep_send_button_stationary() {
    let dc = DibSurface::new(800, 300);
    let mut fonts = FontCache::default();
    let mut panel = Panel {
        dpi: 96,
        ..Default::default()
    };
    let mut view = view_with_body("");
    view.generation = 10;
    view.status_kind = StatusKind::Loading;
    view.original_cjk_chars = 24;
    panel.measure_for_view(dc.dc, &view, 1600, 900, 96, Some(&mut fonts));
    assert!(panel.metrics.stacked);
    assert_eq!(panel.metrics.width, scaled(520, 96));
    panel.view = Some(view.clone());
    panel.rect = Some(rect(0, 0, panel.metrics.width, panel.metrics.height));
    let send_left_start = panel.layout().unwrap().send.left;

    // Early short streaming delta must not shrink width or shift the Send button.
    view.status_kind = StatusKind::Streaming;
    view.body = "This".into();
    panel.measure_for_view(dc.dc, &view, 1600, 900, 96, Some(&mut fonts));
    assert!(panel.metrics.stacked);
    assert_eq!(panel.metrics.width, scaled(520, 96));
    panel.view = Some(view.clone());
    panel.rect = Some(rect(0, 0, panel.metrics.width, panel.metrics.height));
    assert_eq!(panel.layout().unwrap().send.left, send_left_start);

    // Final Ready text in the same generation also stays monotonic non-shrinking.
    view.status_kind = StatusKind::Ready;
    view.body = "Short.".into();
    panel.measure_for_view(dc.dc, &view, 1600, 900, 96, Some(&mut fonts));
    assert!(panel.metrics.stacked);
    assert_eq!(panel.metrics.width, scaled(520, 96));
    panel.view = Some(view.clone());
    panel.rect = Some(rect(0, 0, panel.metrics.width, panel.metrics.height));
    assert_eq!(panel.layout().unwrap().send.left, send_left_start);

    // A new generation resets the monotonic floor so a short draft shrinks cleanly.
    view.generation = 11;
    view.original_cjk_chars = 2;
    view.body = "Hi".into();
    panel.measure_for_view(dc.dc, &view, 1600, 900, 96, Some(&mut fonts));
    assert!(!panel.metrics.stacked);
    assert_eq!(panel.metrics.width, scaled(MIN_CARD_WIDTH, 96));
}

#[test]
fn cubic_ease_out_and_reduced_motion_gate_resize_animations() {
    assert_eq!(ease_out_cubic(0.0), 0.0);
    assert_eq!(ease_out_cubic(1.0), 1.0);
    assert!(ease_out_cubic(0.5) > 0.8);

    let dc = DibSurface::new(600, 200);
    let mut panel = measured_panel(dc.dc, "Hi", 96);
    let start_w = panel.metrics.width;
    panel.metrics.width = 480;
    let t0 = Instant::now();

    // Reduced motion jumps immediately to target size.
    let instant = panel.step_size_animation(t0, 96, false);
    assert_eq!(instant.0, 480);
    assert!(!panel.is_animating());

    // With animations enabled, midpoint advances faster than linear (cubic ease-out).
    let half = t0 + Duration::from_millis((RESIZE_ANIM_MS / 2.0) as u64);
    let _ = panel.step_size_animation(t0, 96, true);
    assert!(panel.is_animating());
    let mid = panel.step_size_animation(half, 96, true);
    let linear_mid = (start_w + 480) / 2;
    assert!(mid.0 > linear_mid && mid.0 < 480);

    let done = panel.step_size_animation(
        t0 + Duration::from_millis(RESIZE_ANIM_MS as u64 + 10),
        96,
        true,
    );
    assert_eq!(done.0, 480);
    assert!(!panel.is_animating());
}

#[test]
fn fade_anim_supports_easing_reversal_and_reduced_motion() {
    let t0 = Instant::now();

    assert!(FadeAnim::fade_in(FADE_IN_START_ALPHA, t0, false).is_none());
    assert!(FadeAnim::fade_in(255, t0, true).is_none());
    assert!(FadeAnim::fade_out(255, t0, false).is_none());
    assert!(FadeAnim::fade_out(0, t0, true).is_none());

    let fade_in = FadeAnim::fade_in(FADE_IN_START_ALPHA, t0, true).unwrap();
    assert_eq!(fade_in.start_alpha(), FADE_IN_START_ALPHA);
    let (mid_alpha, done) = fade_in.sample(t0 + Duration::from_millis(55));
    assert!(!done);
    assert!(mid_alpha > 200 && mid_alpha < 255);
    let (end_alpha, done) = fade_in.sample(t0 + Duration::from_millis(140));
    assert!(done);
    assert_eq!(end_alpha, 255);

    // Mid-fade reversal scales duration proportionally rather than resetting to full length.
    let reverse = FadeAnim::fade_out(128, t0, true).unwrap();
    let (rev_mid, rev_done) = reverse.sample(t0 + Duration::from_millis(25));
    assert!(!rev_done);
    assert!(rev_mid < 128 && rev_mid > 0);
    let (rev_end, rev_done) = reverse.sample(t0 + Duration::from_millis(60));
    assert!(rev_done);
    assert_eq!(rev_end, 0);
}

#[test]
fn normalized_drag_preserves_grab_ratio_across_dpi_changes() {
    let work_96 = rect(0, 0, 1920, 1040);
    let work_192 = rect(1920, 0, 5760, 2080);
    // Grabbed at 75% width, 50% height on a 300x40 bar at 96 DPI.
    let grab_rx = 0.75;
    let grab_ry = 0.5;
    let cursor_96 = POINT { x: 425, y: 220 };
    let r96 = drag_position(cursor_96, grab_rx, grab_ry, (300, 40), work_96);
    assert_eq!(r96, rect(200, 200, 500, 240));

    // Crossed onto a 192 DPI monitor where the bar doubles to 600x80.
    // The grab point at 75% width (450px from left) stays pinned directly under the cursor.
    let cursor_192 = POINT { x: 2500, y: 300 };
    let r192 = drag_position(cursor_192, grab_rx, grab_ry, (600, 80), work_192);
    assert_eq!(r192, rect(2050, 260, 2650, 340));
    assert_eq!(
        ((cursor_192.x - r192.left) as f32 / (r192.right - r192.left) as f32),
        0.75
    );
}

#[test]
fn pause_menu_measures_dynamic_width_for_dpi() -> Result<()> {
    let (model, _, _, _) = pause_fixture();
    let hud = Hud::new(model.shared.clone());
    let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null())? }.0);
    let bar_class =
        WindowClass::register(instance, w!("TranslateMenuWidthTest"), Some(window_proc))?;
    let bar = bar_class.create(&hud, WS_EX_LAYERED)?;
    let mut fonts = FontCache::default();
    let dc = DibSurface::new(600, 200);
    let mut widths = Vec::new();
    for dpi in [96, 144, 192] {
        let mut panel = measured_panel(dc.dc, "Hello", dpi);
        panel.work = rect(0, 0, 2400, 1400);
        let menu = PauseMenu::at_button(bar.0, &panel, &mut fonts).unwrap();
        let w = menu.bounds.right - menu.bounds.left;
        assert!(w >= scaled(166, dpi));
        widths.push(w);
    }
    assert!(widths[0] < widths[1] && widths[1] < widths[2]);
    Ok(())
}

#[test]
fn target_language_gating_skips_matching_drafts_and_clears_on_config_change() {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.on_draft_changed(window, &context, &input("Hello, world!"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(!bar.should_intercept_enter(window, &context, "Hello, world!"));

    bar.on_draft_changed(window, &context, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    bar.shared.config.lock().unwrap().translate.target = TranslateTarget::Chinese;
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());

    bar.shared.config.lock().unwrap().translate.target = TranslateTarget::Japanese;
    bar.on_draft_changed(window, &context, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    bar.on_draft_changed(window, &context, &input("こんにちは"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
}

#[test]
fn view_clears_draft_on_focus_peer_title_privacy_or_post_draft_empty_buffer() {
    use typeriary_poc_capture_win::core::{Access, ContextSnapshot, FocusTextScope};

    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let sources = bar.shared.sources.clone();
    let make_ctx = |peer: Option<&str>, title: &str| RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "editor.exe".into(),
        window_title: title.into(),
        peer_name: peer.map(str::to_owned),
    };
    let make_snap = |peer: Option<&str>, title: &str| ContextSnapshot {
        window_id: window.0,
        process_id: window.1,
        process_name: "editor.exe".into(),
        window_title: title.into(),
        peer_name: peer.map(str::to_owned),
        access: Access::Normal,
        ..Default::default()
    };
    let publish = |snap: &ContextSnapshot,
                   editable: Option<(u64, &str)>,
                   scope_id: Option<u64>,
                   scope: Option<FocusTextScope>,
                   at: Instant| {
        sources.publish_uia(snap, at);
        sources.publish_uia_scope(snap, editable, scope_id, scope, at);
    };

    // 1. Stale empty sample observed before draft.created_at does NOT clear.
    let before = Instant::now() - Duration::from_millis(20);
    let snap_a = make_snap(None, "Chat A");
    publish(
        &snap_a,
        Some((7, "")),
        Some(7),
        Some(FocusTextScope {
            editable: true,
            ..Default::default()
        }),
        before,
    );
    let ctx_a = make_ctx(None, "Chat A");
    bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
    assert!(bar.shared.view().is_some());

    // 2. Suppressed empty sample after draft.created_at does NOT clear.
    let now = Instant::now();
    sources.suppress_uia_edit(window, Some(now + Duration::from_millis(50)));
    publish(
        &snap_a,
        Some((7, "")),
        Some(7),
        Some(FocusTextScope {
            editable: true,
            ..Default::default()
        }),
        now,
    );
    assert!(bar.shared.view().is_some());

    // 3. After suppression ends, fresh empty sample clears.
    thread::sleep(Duration::from_millis(65));
    let after = Instant::now();
    publish(
        &snap_a,
        Some((7, "")),
        Some(7),
        Some(FocusTextScope {
            editable: true,
            ..Default::default()
        }),
        after,
    );
    assert!(bar.shared.view().is_none());

    // 4. Fresh UIA changing focused_control clears view (even with text_scope: None).
    publish(
        &snap_a,
        Some((7, "你好")),
        Some(7),
        Some(FocusTextScope {
            editable: true,
            current_line: Some("你好".into()),
            ..Default::default()
        }),
        after,
    );
    bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    publish(&snap_a, None, Some(99), None, Instant::now());
    assert!(bar.shared.view().is_none());

    // 5. Dirty/unread badges keep the draft, while a different dialog title clears.
    publish(
        &snap_a,
        Some((7, "你好")),
        Some(7),
        Some(FocusTextScope {
            editable: true,
            current_line: Some("你好".into()),
            ..Default::default()
        }),
        Instant::now(),
    );
    bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    publish(
        &make_snap(None, "(1) * Chat A"),
        Some((7, "你好")),
        Some(7),
        None,
        Instant::now(),
    );
    assert!(bar.shared.view().is_some());
    publish(
        &make_snap(None, "Chat B"),
        Some((7, "你好")),
        Some(7),
        None,
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());

    // 6. Peer change (Some -> Some and Some -> None) clears.
    let snap_p1 = make_snap(Some("甲"), "WeChat");
    let ctx_p1 = make_ctx(Some("甲"), "WeChat");
    sources.publish_wechat(window, Some("甲".into()));
    publish(&snap_p1, Some((7, "你好")), Some(7), None, Instant::now());
    bar.on_draft_changed(window, &ctx_p1, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    sources.publish_wechat(window, Some("乙".into()));
    publish(
        &make_snap(Some("乙"), "WeChat"),
        Some((7, "你好")),
        Some(7),
        None,
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());

    sources.publish_wechat(window, Some("甲".into()));
    publish(&snap_p1, Some((7, "你好")), Some(7), None, Instant::now());
    bar.on_draft_changed(window, &ctx_p1, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    sources.publish_wechat(window, None);
    publish(
        &make_snap(None, "WeChat"),
        Some((7, "你好")),
        Some(7),
        None,
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());

    // 7. privacy_denied clears.
    publish(&snap_a, Some((7, "你好")), Some(7), None, Instant::now());
    bar.on_draft_changed(window, &ctx_a, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    sources.publish_uia(
        &ContextSnapshot {
            access: Access::BlockedPassword,
            ..snap_a
        },
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());
}

#[test]
fn numeric_and_punct_drafts_do_not_trigger_translation() {
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    let numeric_drafts = [
        "12345",
        "3.14!",
        "2026-12-19",
        "1,000.50",
        "１２３，４５６！",
        "12:30",
        "100%",
    ];
    for target in [
        TranslateTarget::AutoZhEn,
        TranslateTarget::English,
        TranslateTarget::Chinese,
    ] {
        bar.shared.config.lock().unwrap().translate.target = target;
        for text in numeric_drafts {
            bar.on_draft_changed(window, &context, &input(text), None);
            assert!(
                bar.shared.state.lock().unwrap().draft.is_none(),
                "expected no draft for {text:?} -> {target:?}"
            );
            assert!(
                bar.shared.view().is_none(),
                "expected hidden view for {text:?} -> {target:?}"
            );
            assert!(
                !bar.should_intercept_enter(window, &context, text),
                "expected no enter intercept for {text:?} -> {target:?}"
            );
        }
    }

    bar.shared.config.lock().unwrap().translate.target = TranslateTarget::English;
    bar.on_draft_changed(window, &context, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    bar.on_draft_changed(window, &context, &input("123.45!"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(bar.shared.view().is_none());

    bar.on_draft_changed(window, &context, &input("3点开会"), None);
    assert!(bar.shared.view().is_some());
}

#[test]
fn pure_digit_translation_fallback_closes_bar_without_breaking_digit_prefixed_streams() -> Result<()>
{
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };

    // 1. Shared::view() and should_intercept_enter() auto-clear Ready and Refining pure digits.
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.enter_mode = TranslateEnterMode::Translation;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config.clone());

    bar.on_draft_changed(window, &context, &input("一二三"), None);
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .status = Translation::Ready("12345".into());
    assert!(!bar.should_intercept_enter(window, &context, "一二三"));
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());

    bar.on_draft_changed(window, &context, &input("一二三"), None);
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .status = Translation::Refining {
        base: " １２３ ４５６ ".into(),
        phase: RefinePhase::Waiting,
    };
    assert!(!bar.should_intercept_enter(window, &context, "一二三"));
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());

    // 2. Cached restore (EditableSelection -> EditableCurrentLine) clears when cache holds pure digits.
    let target = FocusTarget::capture(window, None);
    let selection_payload = TranslatePayload {
        kind: TranslateScopeKind::EditableSelection,
        text: "一二三".into(),
        full_text: Some("一二三".into()),
        multiline: false,
    };
    let mut state = bar.shared.state.lock().unwrap();
    let tag = provider_tag(&config, false);
    state
        .cache
        .insert(TranslateTarget::English, tag, "一二三".into(), "123".into());
    state.set_draft(target, context.clone(), &selection_payload, &config);
    assert!(state.draft.is_some());
    state.set_draft(target, context.clone(), &input("一二三"), &config);
    assert!(state.draft.is_none());
    drop(state);

    // 3. Fast-only live translation returning pure digits clears draft and suppresses auto-send.
    {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.enter_mode = TranslateEnterMode::Translation;
        config.translate.target = TranslateTarget::English;
        config.translate.think = false;
        config.translate.debounce_ms = 0;
        let (mut bar, actions) = test_coordinator(config);
        *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
        bar.on_draft_changed(window, &context, &input("一二三"), None);
        let generation = bar
            .shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_ref()
            .unwrap()
            .generation;
        bar.shared
            .state
            .lock()
            .unwrap()
            .draft
            .as_mut()
            .unwrap()
            .pending_auto_send = Some(generation);
        let shared = bar.shared.clone();
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        receive_chat(&backend, "一二三", None)?
            .respond(sse_response(sse_content("123", Some("stop"))))?;
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if bar.shared.state.lock().unwrap().draft.is_none() {
                break;
            }
            ensure!(
                Instant::now() < until,
                "expected fast pure-digit draft to clear"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(bar.shared.view().is_none());
        assert!(actions.try_recv().is_err());
    }

    // 4. Two-stage refinement returning pure digits clears the draft.
    {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.target = TranslateTarget::English;
        config.translate.think = true;
        config.translate.think_delay_ms = 0;
        config.translate.debounce_ms = 0;
        let (mut bar, _) = test_coordinator(config);
        *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
        bar.on_draft_changed(window, &context, &input("一二三"), None);
        let shared = bar.shared.clone();
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        receive_chat(&backend, "一二三", None)?
            .respond(sse_response(sse_content("one two three", Some("stop"))))?;
        receive_chat(&backend, "一二三", Some("one two three"))?.respond(sse_response(
            sse_content("<translation>123</translation>", Some("stop")),
        ))?;
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if bar.shared.state.lock().unwrap().draft.is_none() {
                break;
            }
            ensure!(
                Instant::now() < until,
                "expected refined pure-digit draft to clear"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(bar.shared.view().is_none());
    }

    // 5. Streaming digit-prefixed sentence does NOT close mid-stream and finishes Ready.
    {
        let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
        let mut config = GuiConfig::default();
        config.translate.enabled = true;
        config.translate.target = TranslateTarget::English;
        config.translate.think = false;
        config.translate.debounce_ms = 0;
        let (mut bar, _) = test_coordinator(config);
        *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
        bar.on_draft_changed(window, &context, &input("3点开会"), None);
        let shared = bar.shared.clone();
        bar.workers
            .push(thread::spawn(move || translation_loop(&shared)));
        let mut writer = receive_chat(&backend, "3点开会", None)?.into_writer();
        write!(
            writer,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )?;
        writer.write_all(sse_content("3", None).as_bytes())?;
        writer.flush()?;
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(view) = bar.shared.view()
                && view.display_text() == "3"
            {
                break;
            }
            ensure!(
                Instant::now() < until,
                "expected digit-prefixed partial stream to remain visible"
            );
            thread::sleep(Duration::from_millis(5));
        }
        writer.write_all(sse_content(" PM meeting", Some("stop")).as_bytes())?;
        writer.flush()?;
        drop(writer);
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(view) = bar.shared.view()
                && view.status_label == "就绪"
                && view.display_text() == "3 PM meeting"
            {
                break;
            }
            ensure!(
                Instant::now() < until,
                "expected digit-prefixed stream to finish Ready"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

#[test]
fn compile_lease_pauses_all_paths_and_cannot_be_cleared_by_resume_or_enabled() -> Result<()> {
    let dir = ScratchDir::new()?;
    let coord = CompileCoordinator::new(dir.path());
    let (bar, actions, window, context) = pause_fixture();
    bar.set_compile_coordinator(coord.clone());

    // Acquire exclusive compile lease.
    let guard = coord.acquire("compile-1", ExecutionSource::ManualGui)?;
    assert!(bar.shared.is_compile_paused());

    // Calling resume_all or setting translate.enabled = true MUST NOT clear compile pause!
    bar.shared.pause.lock().unwrap().resume_all();
    bar.shared.config.lock().unwrap().translate.enabled = true;
    assert!(bar.shared.is_compile_paused());

    // New drafts are rejected and not queued; Enter is never intercepted.
    bar.on_draft_changed(window, &context, &input("复盘期间输入"), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(!bar.should_intercept_enter(window, &context, "复盘期间输入"));

    // Transient HUD notice says "复盘中，翻译已暂停".
    let notice = bar.shared.view().expect("compile pause notice view");
    assert_eq!(notice.status_kind, StatusKind::Paused);
    assert_eq!(notice.status_label, "复盘中，翻译已暂停");

    // Mid-intercepted Enter when compile starts: keep original text, notify user, NEVER send!
    bar.request_send_translation(window, context.clone(), "已拦截文本".into(), None);
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(actions.try_recv().is_err());
    let intercept_notice = bar.shared.view().expect("intercept notice view");
    assert_eq!(intercept_notice.status_kind, StatusKind::Paused);
    assert!(intercept_notice.status_label.contains("已保留原文"));

    // After compile lease ends, pause clears, paused drafts are NOT replayed,
    // and user flags (session_paused / enabled) are re-read cleanly!
    drop(guard);
    assert!(!bar.shared.is_compile_paused());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
    assert!(bar.shared.view().is_none());

    // Session pause still applies if set while compile ran.
    bar.shared.pause.lock().unwrap().pause_session();
    bar.on_draft_changed(window, &context, &input("仍暂停"), None);
    assert!(!bar.should_intercept_enter(window, &context, "仍暂停"));

    bar.shared.pause.lock().unwrap().resume_all();
    bar.on_draft_changed(window, &context, &input("恢复后新输入"), None);
    assert!(bar.should_intercept_enter(window, &context, "恢复后新输入"));
    Ok(())
}

#[test]
fn status_views_distinguish_busy_waking_offline_and_paused() {
    let config = GuiConfig::default();
    let target = FocusTarget {
        window: (0, 0),
        control: 0,
        anchor: None,
        anchor_window: None,
    };
    let context = RimeContext {
        window_id: 0,
        process_id: 0,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    let mut state = State::default();
    state.set_draft(target, context, &input("你好"), &config);
    let draft = state.draft.as_mut().unwrap();

    for (status, expected_kind, expected_label) in [
        (Translation::Busy, StatusKind::Busy, "本机模型忙碌"),
        (Translation::Waking, StatusKind::Waking, "正在唤醒本机模型…"),
        (
            Translation::Offline("connection refused".into()),
            StatusKind::Offline,
            "本机服务离线",
        ),
    ] {
        draft.status = status;
        let view = View::from_draft(draft, &config, None);
        assert_eq!(view.status_kind, expected_kind);
        assert_eq!(view.status_label, expected_label);
    }
}

#[test]
fn resolve_target_for_translation_respects_compile_pause() -> Result<()> {
    let dir = ScratchDir::new()?;
    let coord = CompileCoordinator::new(dir.path());
    let (bar, _, _, _) = pause_fixture();
    bar.set_data_dir(dir.path().to_path_buf());
    bar.set_compile_coordinator(coord.clone());
    let cfg = GuiConfig::default();

    // Missing files -> BuiltinOffline (never starts or downloads).
    assert!(matches!(
        bar.shared.resolve_target_for_translation(&cfg, 1),
        crate::translate::TranslationTargetResolution::BuiltinOffline
    ));

    // Active compile lease -> NotConfigured.
    let guard = coord.acquire("compile-wake-guard", ExecutionSource::ManualGui)?;
    assert!(matches!(
        bar.shared.resolve_target_for_translation(&cfg, 1),
        crate::translate::TranslationTargetResolution::NotConfigured
    ));
    drop(guard);
    Ok(())
}

#[test]
fn fast_compile_pause_reflects_in_process_transitions_immediately() -> Result<()> {
    let dir = ScratchDir::new()?;
    let coord = CompileCoordinator::new(dir.path());
    let (bar, _, _, _) = pause_fixture();
    bar.set_compile_coordinator(coord.clone());

    assert!(!bar.shared.is_compile_paused());
    assert!(!bar.shared.is_compile_paused_uncached());

    let mut guard = coord.acquire("fast-pause-1", ExecutionSource::ManualGui)?;
    assert!(bar.shared.is_compile_paused());
    assert!(bar.shared.is_compile_paused_uncached());

    guard.set_phase(crate::inference::coordination::CompilePhase::Running)?;
    assert!(bar.shared.is_compile_paused());

    guard.release()?;
    assert!(!bar.shared.is_compile_paused());
    assert!(!bar.shared.is_compile_paused_uncached());

    // Simulate an out-of-process external lease file write while fast cache is warm (false).
    let raw_lease = serde_json::json!({
        "last_generation": 10,
        "active": {
            "job_id": "external-cli-job",
            "lease_generation": 10,
            "source": "cli",
            "phase": "running",
            "owner_pid": std::process::id(),
            "owner_create_time": crate::net_util::current_process_create_time(),
            "started_at_ms": 1,
            "heartbeat_at_ms": 1,
            "cancel_requested": false
        }
    });
    std::fs::write(coord.lease_path(), serde_json::to_vec(&raw_lease)?)?;
    // Pre-flight uncached check sees the external lease immediately with zero TTL lag.
    assert!(bar.shared.is_compile_paused_uncached());
    // Fast cache still holds `false` until its 120ms TTL expires.
    assert!(!bar.shared.is_compile_paused());
    thread::sleep(Duration::from_millis(140));
    assert!(bar.shared.is_compile_paused());

    std::fs::remove_file(coord.lease_path())?;
    assert!(!bar.shared.is_compile_paused_uncached());
    Ok(())
}

#[test]
fn translation_agent_build_runs_outside_hud_locks() -> Result<()> {
    let backend = Server::http("127.0.0.1:0").map_err(anyhow::Error::msg)?;
    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.target = TranslateTarget::English;
    config.translate.think = false;
    config.translate.debounce_ms = 0;
    let (mut bar, _) = test_coordinator(config);
    *bar.shared.test_target.lock().unwrap() = Some(mock_local_target(&backend));
    let window = foreground_window();
    let context = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "test".into(),
        window_title: String::new(),
        peer_name: None,
    };
    bar.on_draft_changed(window, &context, &input("你好"), None);

    let shared = bar.shared.clone();
    bar.workers
        .push(thread::spawn(move || translation_loop(&shared)));

    // Wait for the request to reach the mock server (so agent construction finished).
    let req = receive_chat(&backend, "你好", None)?;
    // HUD view() must remain immediately responsive while translation is in flight.
    let started = Instant::now();
    let view = bar.shared.view().expect("in-flight draft view");
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "HUD view() stalled for {:?}",
        started.elapsed()
    );
    assert_eq!(view.status_kind, StatusKind::Loading);

    req.respond(sse_response(sse_content("Hello", Some("stop"))))?;
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(view) = bar.shared.view()
            && view.status_kind == StatusKind::Ready
            && view.display_text() == "Hello"
        {
            break;
        }
        ensure!(
            Instant::now() < until,
            "expected translation to finish Ready"
        );
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn late_wechat_peer_arrival_adopts_without_hiding_then_peer_switch_clears() {
    use typeriary_poc_capture_win::core::{Access, ContextSnapshot};

    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let sources = bar.shared.sources.clone();
    let anon_ctx = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "wechat.exe".into(),
        window_title: "WeChat".into(),
        peer_name: None,
    };

    // Start typing before WeChat OCR returns the peer name.
    bar.on_draft_changed(window, &anon_ctx, &input("你好"), None);
    {
        let mut state = bar.shared.state.lock().unwrap();
        state.draft.as_mut().unwrap().dialog_title = Some("WeChat".into());
    }
    assert!(bar.shared.view().is_some());

    // OCR finishes late: Shared::view() must adopt "张三" and clear dialog_title without hiding.
    sources.publish_wechat(window, Some("张三".into()));
    assert!(bar.shared.view().is_some());
    {
        let state = bar.shared.state.lock().unwrap();
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.context.peer_name.as_deref(), Some("张三"));
        assert_eq!(draft.dialog_title, None);
    }

    // Switching to a different peer clears immediately.
    sources.publish_wechat(window, Some("李四".into()));
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());

    // Muted late-arriving peer is immediately hidden upon adoption.
    sources.publish_wechat(window, None);
    bar.shared
        .pause
        .lock()
        .unwrap()
        .mute_scope(TranslatePauseScope {
            window_id: window.0,
            process_id: window.1,
            control_id: 0,
            peer_name: Some("静音会话".into()),
            app: "wechat.exe".into(),
        });
    bar.on_draft_changed(window, &anon_ctx, &input("再见"), None);
    assert!(bar.shared.view().is_some());
    sources.publish_wechat(window, Some("静音会话".into()));
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());

    // After adoption, dropping peer to None with fresh Normal UIA still clears immediately.
    bar.shared.pause.lock().unwrap().resume_all();
    sources.publish_wechat(window, Some("张三".into()));
    let peer_ctx = RimeContext {
        peer_name: Some("张三".into()),
        ..anon_ctx
    };
    bar.on_draft_changed(window, &peer_ctx, &input("你好"), None);
    assert!(bar.shared.view().is_some());
    sources.publish_wechat(window, None);
    sources.publish_uia(
        &ContextSnapshot {
            window_id: window.0,
            process_id: window.1,
            process_name: "wechat.exe".into(),
            window_title: "WeChat".into(),
            access: Access::Normal,
            ..Default::default()
        },
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());
}

#[test]
fn unavailable_uia_keeps_view_alive_past_control_ttl_while_password_hides() {
    use typeriary_poc_capture_win::core::{Access, ContextSnapshot};

    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let sources = bar.shared.sources.clone();
    let ctx = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "custom.exe".into(),
        window_title: "Custom".into(),
        peer_name: None,
    };

    // Seed draft with a saved UIA control id that has aged out of focused_control (> 500ms).
    bar.on_draft_changed(window, &ctx, &input("你好"), None);
    bar.shared
        .state
        .lock()
        .unwrap()
        .draft
        .as_mut()
        .unwrap()
        .uia_control = Some(42);

    // Fresh Access::Unavailable snapshot must NOT masquerade as fresh UIA and kill the view.
    sources.publish_uia(
        &ContextSnapshot {
            window_id: window.0,
            process_id: window.1,
            process_name: "custom.exe".into(),
            window_title: "Custom".into(),
            access: Access::Unavailable,
            ..Default::default()
        },
        Instant::now(),
    );
    assert!(bar.shared.view().is_some());

    // Hard privacy denial (BlockedPassword) still immediately hides the view.
    sources.publish_uia(
        &ContextSnapshot {
            window_id: window.0,
            process_id: window.1,
            process_name: "custom.exe".into(),
            window_title: "Custom".into(),
            access: Access::BlockedPassword,
            ..Default::default()
        },
        Instant::now(),
    );
    assert!(bar.shared.view().is_none());
    assert!(bar.shared.state.lock().unwrap().draft.is_none());
}

#[test]
fn focus_target_same_focus_tolerates_zero_control_and_separates_distinct_controls() {
    let window = (10, 20);
    let make = |control| FocusTarget {
        window,
        control,
        anchor: None,
        anchor_window: None,
    };
    assert!(make(100).same_focus(make(100)));
    assert!(make(100).same_focus(make(0)));
    assert!(make(0).same_focus(make(100)));
    assert!(!make(100).same_focus(make(200)));
    assert!(!make(100).same_focus(FocusTarget {
        window: (10, 21),
        control: 0,
        anchor: None,
        anchor_window: None,
    }));
}

#[test]
fn draft_focus_remains_valid_during_injection_and_aborts_on_real_control_switch() {
    use typeriary_poc_capture_win::core::{Access, ContextSnapshot};

    let mut config = GuiConfig::default();
    config.translate.enabled = true;
    config.translate.target = TranslateTarget::English;
    let (bar, _) = test_coordinator(config);
    let window = foreground_window();
    let sources = bar.shared.sources.clone();
    let ctx = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "custom.exe".into(),
        window_title: "Custom".into(),
        peer_name: None,
    };
    let snap = ContextSnapshot {
        window_id: window.0,
        process_id: window.1,
        process_name: "custom.exe".into(),
        window_title: "Custom".into(),
        access: Access::Normal,
        ..Default::default()
    };

    let t0 = Instant::now();
    sources.publish_uia(&snap, t0);
    sources.publish_uia_scope(&snap, Some((7, "你好")), Some(7), None, t0);
    bar.on_draft_changed(window, &ctx, &input("你好"), None);

    // Confirm draft recorded uia_control == Some(7).
    let draft_snapshot = bar.shared.state.lock().unwrap().draft.clone().unwrap();
    assert_eq!(draft_snapshot.uia_control, Some(7));

    // Begin injection: focus must remain valid and HUD view must NOT vanish.
    sources.set_injecting(true);
    let t1 = Instant::now();
    assert!(bar.shared.draft_focus_valid(&draft_snapshot, t1));
    assert!(bar.shared.view().is_some());

    // Real focus switch to another control mid-injection must immediately invalidate focus.
    let t2 = t1 + Duration::from_millis(10);
    sources.publish_uia_scope(&snap, Some((99, "别的框")), Some(99), None, t2);
    assert!(!bar.shared.draft_focus_valid(&draft_snapshot, t2));
    assert!(bar.shared.view().is_none());

    sources.set_injecting(false);
}

#[test]
fn cloud_translate_disables_think_shows_idle_label_and_blocks_secrets() {
    let mut cfg = GuiConfig::default();
    cfg.translate.enabled = true;
    cfg.translate.think = true;
    cfg.translate.backend = crate::config::TranslateBackendMode::Cloud;
    cfg.translate.cloud.provider = crate::config::TranslateCloudProvider::Glm;
    cfg.translate.cloud.glm.api_key = Some("sk-hud-cloud-test-1234".into());

    let (bar, _) = test_coordinator(cfg.clone());
    let window = (101, 202);
    let ctx = RimeContext {
        app: "custom.exe".into(),
        window_title: "Chat".into(),
        peer_name: Some("Alice".into()),
        window_id: window.0,
        process_id: window.1,
    };

    // Draft enters Debouncing with cloud idle prompt and think disabled.
    {
        let mut state = bar.shared.state.lock().unwrap();
        state.set_draft(
            FocusTarget {
                window,
                control: 0,
                anchor: None,
                anchor_window: None,
            },
            ctx,
            &input("你好世界"),
            &cfg,
        );
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.settings.is_cloud);
        assert!(!draft.settings.think);
        assert!(draft.settings.debounce_ms >= 1000);
        let view = View::from_draft(draft, &cfg, None);
        assert!(!view.think_supported);
        assert!(!view.think_enabled);
        assert_eq!(view.status_label, "停顿后翻译…");
        assert_eq!(view.layout_text(), "停顿后翻译…");
        assert_eq!(view.cloud_provider_label, Some("智谱 GLM"));
        assert!(tooltip_for(&view, HoverTarget::Button(Button::Think)).contains("仅本机模型支持"));
    }

    // Secret detection blocks cloud draft before any network call.
    assert!(crate::translate::contains_outbound_secret(
        "key=sk-proj-secret1234567890"
    ));
}

#[test]
fn cloud_translate_loop_waits_full_1000ms_and_blocks_secret_without_hitting_server() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}/api/paas/v4");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_server);
    let mock = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            if let Ok(Some(mut req)) = server.recv_timeout(Duration::from_millis(100)) {
                let _ = std::io::copy(req.as_reader(), &mut std::io::sink());
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = req.respond(
                    tiny_http::Response::from_string(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n",
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/event-stream").unwrap(),
                    ),
                );
            }
        }
    });

    let mut cfg = GuiConfig::default();
    cfg.translate.enabled = true;
    cfg.translate.think = true;
    cfg.translate.backend = crate::config::TranslateBackendMode::Cloud;
    cfg.translate.cloud.provider = crate::config::TranslateCloudProvider::Glm;
    cfg.translate.cloud.glm.api_key = Some("sk-hud-idle-test-5678".into());
    cfg.translate.cloud_debounce_ms = 1000;

    let (bar, _) = test_coordinator(cfg.clone());
    let cloud = crate::inference::routing::VerifiedCloudTranslateTarget::from_test_loopback(
        crate::config::TranslateCloudProvider::Glm,
        &base_url,
        "glm-4.5-flash",
        Some("sk-hud-idle-test-5678"),
        1,
    )
    .unwrap();
    *bar.shared.test_translation_target.lock().unwrap() = Some(
        crate::inference::routing::VerifiedTranslationTarget::Cloud(cloud),
    );

    let window = foreground_window();
    let ctx = RimeContext {
        app: "custom.exe".into(),
        window_title: "Chat".into(),
        peer_name: Some("Bob".into()),
        window_id: window.0,
        process_id: window.1,
    };

    let shared_worker = Arc::clone(&bar.shared);
    let worker = std::thread::spawn(move || translation_loop(&shared_worker));

    // 1. Normal draft must NOT trigger before 1000ms idle wait, and must fire once (single-stage).
    bar.on_draft_changed(window, &ctx, &input("你好"), None);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "cloud translation must wait >1000ms after input stops"
    );

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(d) = bar.shared.state.lock().unwrap().draft.as_ref()
            && matches!(d.status, Translation::Ready(ref t) if t == "Hello")
        {
            break;
        }
        if Instant::now() >= ready_deadline {
            let status_dbg =
                bar.shared
                    .state
                    .lock()
                    .unwrap()
                    .draft
                    .as_ref()
                    .map(|d| match &d.status {
                        Translation::Debouncing => "Debouncing".into(),
                        Translation::Waking => "Waking".into(),
                        Translation::Thinking => "Thinking".into(),
                        Translation::Translating(s) => format!("Translating({s})"),
                        Translation::Refining { base, .. } => format!("Refining({base})"),
                        Translation::Busy => "Busy".into(),
                        Translation::Offline(m) => format!("Offline({m})"),
                        Translation::Ready(s) => format!("Ready({s})"),
                        Translation::Failed(m) => format!("Failed({m})"),
                    });
            panic!(
                "normal cloud draft did not finish after idle wait (hits={}, status={status_dbg:?})",
                hits.load(Ordering::SeqCst)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Secret draft with elapsed idle timer is blocked locally with 0 additional requests.
    {
        let mut state = bar.shared.state.lock().unwrap();
        state.set_draft(
            FocusTarget {
                window,
                control: 0,
                anchor: None,
                anchor_window: None,
            },
            ctx,
            &input("sk-proj-abc1234567890"),
            &cfg,
        );
        state.draft.as_mut().unwrap().edited_at = Some(Instant::now() - Duration::from_secs(2));
        bar.shared.wake.notify_all();
    }
    let secret_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(d) = bar.shared.state.lock().unwrap().draft.as_ref()
            && matches!(d.status, Translation::Failed(ref m) if m == crate::translate::CLOUD_SECRET_BLOCKED_MSG)
        {
            break;
        }
        assert!(
            Instant::now() < secret_deadline,
            "secret draft was not blocked"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    {
        let mut state = bar.shared.state.lock().unwrap();
        bar.shared.stopped.store(true, Ordering::Release);
        state.clear_draft();
        bar.shared.wake.notify_all();
    }
    stop_server.store(true, Ordering::Release);
    let _ = worker.join();
    let _ = mock.join();
}

#[test]
fn can_probe_selection_respects_enabled_and_pause_scopes() {
    let mut cfg = GuiConfig::default();
    cfg.translate.enabled = true;
    let (bar, _actions) = test_coordinator(cfg);
    let window = foreground_window();
    let ctx_a = RimeContext {
        window_id: window.0,
        process_id: window.1,
        app: "dingtalk.exe".into(),
        window_title: "钉钉".into(),
        peer_name: Some("Alice".into()),
    };
    let ctx_b = RimeContext {
        peer_name: Some("Bob".into()),
        ..ctx_a.clone()
    };

    assert!(bar.can_probe_selection(window, &ctx_a));

    // Muting one dialog blocks probing in that dialog while keeping others active.
    bar.shared.pause.lock().unwrap().mute_scope(TranslatePauseScope {
        window_id: window.0,
        process_id: window.1,
        control_id: 0,
        peer_name: Some("Alice".into()),
        app: "dingtalk.exe".into(),
    });
    assert!(!bar.can_probe_selection(window, &ctx_a));
    assert!(bar.can_probe_selection(window, &ctx_b));

    // Session pause blocks all dialogs.
    bar.shared.pause.lock().unwrap().pause_session();
    assert!(!bar.can_probe_selection(window, &ctx_b));
    bar.shared.pause.lock().unwrap().resume_all();
    assert!(bar.can_probe_selection(window, &ctx_a));

    // Disabling live translation permanently blocks probing.
    bar.shared.config.lock().unwrap().translate.enabled = false;
    assert!(!bar.can_probe_selection(window, &ctx_a));
    bar.shared.config.lock().unwrap().translate.enabled = true;
    assert!(bar.can_probe_selection(window, &ctx_a));

    // Stopped coordinator never probes.
    bar.shared.stopped.store(true, std::sync::atomic::Ordering::Release);
    assert!(!bar.can_probe_selection(window, &ctx_a));
}

#[test]
fn read_only_selection_reopens_after_close_when_new_text_is_selected() {
    let mut cfg = GuiConfig::default();
    cfg.translate.enabled = true;
    let mut state = State::default();
    let target = FocusTarget {
        window: (77, 88),
        control: 0,
        anchor: Some(AnchorRect {
            left: 100,
            top: 200,
            right: 250,
            bottom: 224,
        }),
        anchor_window: None,
    };
    let ctx = RimeContext {
        window_id: 77,
        process_id: 88,
        app: "dingtalk.exe".into(),
        window_title: "钉钉".into(),
        peer_name: None,
    };
    let first = TranslatePayload {
        kind: TranslateScopeKind::ReadOnlySelection,
        text: "第一段文本".into(),
        full_text: None,
        multiline: false,
    };
    state.set_draft(target, ctx.clone(), &first, &cfg);
    state.temporary_position = Some((300, 400));
    state.draft.as_mut().unwrap().closed = true;

    // Re-selecting a DIFFERENT read-only text in the same window must reopen the bar at the new anchor.
    let second = TranslatePayload {
        kind: TranslateScopeKind::ReadOnlySelection,
        text: "第二段文本".into(),
        full_text: None,
        multiline: false,
    };
    state.set_draft(target, ctx.clone(), &second, &cfg);
    let draft = state.draft.as_ref().unwrap();
    assert!(!draft.closed);
    assert!(state.temporary_position.is_none());
    assert_eq!(draft.original, "第二段文本");

    // In contrast, closing an EditableCurrentLine draft still keeps it closed across further edits in the same box.
    state.clear_draft();
    state.set_draft(target, ctx.clone(), &input("草稿一"), &cfg);
    state.draft.as_mut().unwrap().closed = true;
    state.set_draft(target, ctx, &input("草稿一二"), &cfg);
    assert!(state.draft.as_ref().unwrap().closed);
}
