//! Offline UI workload. Included only in a disposable copy by measure.py.
use super::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{PhysicalSize, Rgb8Pixel};
use std::{rc::Rc, time::Instant};
use tianyi_core::task::{Task, TaskDirection, TaskStatus};
use tianyi_core::transfer::{download_impl, DownloadOptions, DownloadOutcome};

mod native;

struct BenchWindow(Rc<MinimalSoftwareWindow>);
impl Platform for BenchWindow {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn data(n: usize) -> Vec<FileObject> {
    (0..n)
        .map(|i| FileObject {
            id: format!("{i:016}"),
            name: format!("工作资料_{i:05}_quarterly-report.xlsx"),
            size: 12_345_678 + i as i64,
            last_op_time: "2026-11-01 12:03:44".into(),
            ..Default::default()
        })
        .collect()
}

fn idle(draw: &mut impl FnMut(), seconds: u64) {
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
        draw();
    }
}

fn show_directory(ui: &MainWindow, c: &Arc<Controller>) {
    ui.set_logged_in(true);
    ui.set_account_name("demo@example.invalid".into());
    ui.set_account_initial("D".into());
    ui.set_total_space("4.00 TB".into());
    ui.set_used_space("1.62 TB".into());
    ui.set_capacity_ratio(0.405);
    ui.set_list_state("ready".into());
    c.bench_rows(data(1000));
    c.refresh_transfers();
}

pub fn run() -> anyhow::Result<()> {
    let case = std::env::args().nth(1).unwrap();
    let seconds = std::env::var("TY_IDLE_SECONDS")?.parse()?;
    let dest = PathBuf::from(std::env::var_os("TY_TEST_ROOT").unwrap());
    let base = std::env::var("TY_TEST_URL")?;
    assert!(base.starts_with("http://127.0.0.1:"));
    if case == "native" {
        return native::run(seconds);
    }
    let win = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(BenchWindow(win.clone())))?;
    let ui = MainWindow::new()?;
    let _ = slint::select_bundled_translation("");
    let c = Controller::new(ui.as_weak(), Arc::new(Backend::new(ui.as_weak())));
    ui.show()?;
    win.set_size(PhysicalSize::new(1180, 760));
    let mut pixels = vec![Rgb8Pixel::default(); 1180 * 760];
    let mut draw = || {
        slint::platform::update_timers_and_animations();
        c.tick();
        win.draw_if_needed(|r| {
            r.render(&mut pixels, 1180);
        });
    };
    draw();
    show_directory(&ui, &c);
    draw();
    std::thread::sleep(Duration::from_millis(320));
    draw();
    let begin = Instant::now();
    println!("phase start");
    if case == "idle" {
        println!("phase initial");
        idle(&mut draw, seconds);
        println!("phase navigation");
        for cycle in 0..3 {
            for page in [2, 3, 4, 5, 0] {
                let t = Instant::now();
                ui.set_current_page(page);
                if page == 5 {
                    c.mount_page_opened();
                }
                draw();
                println!("time page-{cycle}-{page} {}", t.elapsed().as_micros());
                std::thread::sleep(Duration::from_millis(280));
                draw();
            }
        }
        println!("phase return");
        idle(&mut draw, seconds);
        println!("phase logout");
        c.logout();
        idle(&mut draw, 2);
    } else if case.starts_with("list") {
        let count = case.trim_start_matches("list").parse::<usize>()?;
        c.bench_rows(data(count));
        draw();
        for i in 0..100 {
            let id = format!("{:016}", i % 12);
            let t = Instant::now();
            c.handle_select_item(&id, false, false);
            draw();
            println!("time select {}", t.elapsed().as_micros());
        }
        c.handle_select_item("0000000000000099", false, true);
        draw();
        c.sort_changed(1);
        draw();
        c.bench_rows(data(200));
        draw();
        c.bench_rows(data(count));
        draw();
        println!("phase list-rest");
        idle(&mut draw, 2);
        println!("phase logout");
        c.logout();
        idle(&mut draw, 2);
    } else {
        let client = Arc::new(TianyiClient::new(
            AppConfig::default_config(),
            Default::default(),
        ));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?;
        if case.starts_with("preview") {
            let size: u64 = case.trim_start_matches("preview").parse()?;
            let url = format!("{base}/{size}");
            let t = Instant::now();
            let path = runtime.block_on(c.bench_preview(&client, &url, "preview.bin", &dest))?;
            println!("time ready {}", t.elapsed().as_micros());
            assert_eq!(std::fs::metadata(path)?.len(), size << 20);
        } else {
            let count = case.trim_start_matches("download").parse::<u64>()?;
            let size = 128u64 << 20;
            let mut jobs = Vec::new();
            let t = Instant::now();
            for id in 1..=count {
                let path = dest.join(format!("file-{id}.bin"));
                c.tasks.add(Task {
                    id,
                    direction: TaskDirection::Download,
                    file_name: format!("file-{id}.bin"),
                    file_size: size,
                    local_path: path.clone(),
                    remote_folder_id: "test".into(),
                    status: TaskStatus::Running,
                    progress: 0.,
                    bytes_done: 0,
                    speed: 0,
                    last_done: 0,
                    last_speed_time: 0,
                    error: None,
                    created_at: 1,
                });
                let cb = c.progress_callback(id, size);
                let client = client.clone();
                let url = format!("{base}/128");
                jobs.push(runtime.spawn(async move {
                    let outcome = download_impl(
                        &client,
                        "test",
                        size,
                        &path,
                        &DownloadOptions::default(),
                        cb,
                        &TransferControl::new(),
                        Some(&url),
                    )
                    .await
                    .unwrap();
                    assert_eq!(outcome, DownloadOutcome::Completed);
                    assert_eq!(std::fs::metadata(path).unwrap().len(), size);
                }));
            }
            c.refresh_transfers();
            let mut row = 0;
            while jobs.iter().any(|h| !h.is_finished()) {
                let id = format!("{:016}", row % 12);
                let start = Instant::now();
                c.handle_select_item(&id, false, false);
                draw();
                println!("time select {}", start.elapsed().as_micros());
                row += 1;
                std::thread::sleep(Duration::from_millis(16));
            }
            for j in jobs {
                runtime.block_on(j)?;
            }
            println!("time transfer {}", t.elapsed().as_micros());
        }
    }
    println!("time elapsed {}", begin.elapsed().as_micros());
    std::thread::sleep(Duration::from_millis(40));
    Ok(())
}
