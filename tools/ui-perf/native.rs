//! Opt-in counterpart of the offscreen idle workload. No accounts or cloud traffic.
use super::*;
use slint::winit_030::winit::{platform::windows::WindowAttributesExtWindows, window::WindowLevel};
use slint::{LogicalSize, RenderingState, Timer, TimerMode};
use std::cell::Cell;

const PAGES: [i32; 5] = [2, 3, 4, 5, 0];

struct Script {
    ui: MainWindow,
    controller: Arc<Controller>,
    idle: Duration,
    start: Instant,
    pending: Rc<Cell<Option<(usize, i32, Instant)>>>,
}

impl Script {
    fn advance(self, step: usize) {
        let pages = 3 * PAGES.len();
        let delay = if step < pages {
            if step == 0 {
                println!("phase navigation");
            }
            let page = PAGES[step % PAGES.len()];
            self.pending
                .set(Some((step / PAGES.len(), page, Instant::now())));
            // Both versions already notify the controller when entering the mount page.
            self.ui.set_current_page(page);
            Duration::from_millis(280)
        } else if step == pages {
            self.pending.set(None);
            println!("phase return");
            self.idle
        } else if step == pages + 1 {
            println!("phase logout");
            self.controller.logout();
            Duration::from_secs(2)
        } else {
            println!("time elapsed {}", self.start.elapsed().as_micros());
            slint::quit_event_loop().unwrap();
            return;
        };
        Timer::single_shot(delay, move || self.advance(step + 1));
    }
}

pub(super) fn run(seconds: u64) -> anyhow::Result<()> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|a| {
            a.with_active(false)
                .with_window_level(WindowLevel::AlwaysOnBottom)
                .with_skip_taskbar(true)
        })
        .select()?;
    let ui = MainWindow::new()?;
    let _ = slint::select_bundled_translation("");
    let c = Controller::new(ui.as_weak(), Arc::new(Backend::new(ui.as_weak())));
    let drag = Box::leak(Box::new(crate::DragDropState::new()));
    crate::install_window_events(&ui.as_weak(), drag);
    c.set_drag_state(drag);
    c.spawn_background();
    let ticker = Timer::default();
    let poll = Timer::default();
    let tasks = Arc::clone(&c);
    let theme = Arc::clone(&c);
    ticker.start(
        TimerMode::Repeated,
        Duration::from_millis(crate::TICK_MS),
        move || tasks.tick(),
    );
    poll.start(
        TimerMode::Repeated,
        Duration::from_secs(crate::THEME_POLL_SECS),
        move || theme.poll_system_theme(),
    );

    let pending = Rc::new(Cell::new(None::<(usize, i32, Instant)>));
    let frame = Rc::clone(&pending);
    // Only report page timings if the renderer exposes actual frame completion.
    if ui
        .window()
        .set_rendering_notifier(move |state, _| {
            if matches!(state, RenderingState::AfterRendering) {
                if let Some((cycle, page, start)) = frame.take() {
                    println!("time page-{cycle}-{page} {}", start.elapsed().as_micros());
                }
            }
        })
        .is_err()
    {
        println!("window frame-notifier-unavailable");
    }
    ui.window().set_size(LogicalSize::new(1180., 760.));
    ui.show()?;
    let window = ui.clone_strong();
    Timer::single_shot(Duration::from_millis(320), move || {
        show_directory(&window, &c);
        Timer::single_shot(Duration::from_millis(320), move || {
            let size = window.window().size();
            let scale = window.window().scale_factor();
            println!("window {}x{} scale {scale}", size.width, size.height);
            let idle = Duration::from_secs(seconds);
            let script = Script {
                ui: window,
                controller: c,
                idle,
                start: Instant::now(),
                pending,
            };
            println!("phase start");
            println!("phase initial");
            Timer::single_shot(idle, move || script.advance(0));
        });
    });
    slint::run_event_loop()?;
    ui.hide()?;
    Ok(())
}
