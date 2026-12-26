"""Measure a clean copy of either the historical or current GUI on Windows.

Requires Python 3.10+, psutil and the project's Rust toolchain. The benchmark
uses the GUI controller and Slint software rendering by default. Opt in to a
real winit window with --cases native. All HTTP requests target a fixture on
loopback. The account, directory, workload and temp files are local.
"""
import argparse
import csv
import http.server
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time

import psutil

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
CASES = ["idle", "list1000", "list10000", "preview32", "preview256", "download1", "download3"]


def replace(path, old, new):
    text = path.read_text(encoding="utf8")
    if text.count(old) != 1:
        raise ValueError(f"Unexpected source in {path.name}: {old}")
    path.write_text(text.replace(old, new), encoding="utf8")


def adapt_probe(gui, core):
    """Keep the checked-in historical probes usable with either source tree."""
    probe = gui / "controller/probe.rs"
    native = gui / "controller/probe/native.rs"
    if "fn runtime()" in (gui / "backend.rs").read_text(encoding="utf8"):
        for path in (probe, native):
            replace(path, "let c = Controller::new(ui.as_weak(), Arc::new(Backend::new(ui.as_weak())));",
                    "let backend = crate::backend::runtime()?;\n"
                    "    let c = Controller::new(ui.as_weak(), backend.handle().clone());")
        replace(native, "    let drag = Box::leak(Box::new(crate::DragDropState::new()));\n"
                        "    crate::install_window_events(&ui.as_weak(), drag);\n"
                        "    c.set_drag_state(drag);",
                "    crate::install_window_events(&ui.as_weak());")

    if "pub scope: TaskScope" in (core / "task.rs").read_text(encoding="utf8"):
        replace(probe, "                    created_at: 1,", "                    created_at: 1,\n"
                "                    scope: Default::default(),")

    transfer = core / "transfer.rs"
    download = core / "transfer/download.rs"
    if not download.exists():
        replace(transfer, "\nasync fn download_impl(", "\npub async fn download_impl(")
        return

    # Expose the same loopback-only source used by unit tests in this temporary copy.
    replace(download, "pub(super) async fn download_impl(", "pub async fn download_impl(")
    replace(download, "pub(super) enum DownloadSource", "pub enum DownloadSource")
    replace(download, "    #[cfg(test)]\n    Direct(", "    Direct(")
    replace(download, "            #[cfg(test)]\n            Self::Direct(", "            Self::Direct(")
    replace(core / "transfer/download/destination.rs",
            "        #[cfg(test)]\n        DownloadSource::Direct(", "        DownloadSource::Direct(")
    replace(transfer, "pub use download::{", "pub use download::{download_impl, DownloadSource,")
    replace(probe, '                        "test",',
            '                        tianyi_core::transfer::DownloadSource::Direct(&url),')
    replace(probe, "                        Some(&url),\n", "")


def build(source, dest):
    # Keep all fixtures and access to private helpers out of product binaries.
    target = ROOT / "target" / "ui-perf"
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as tmp:
        root = Path(tmp)
        for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
            shutil.copyfile(source / name, root / name)
        shutil.copytree(source / "crates", root / "crates")
        gui = root / "crates/tianyi-gui/src"
        ctrl = gui / "controller"
        replace(ctrl / "mod.rs", "mod dnd;", "pub mod probe;\nmod dnd;")
        replace(ctrl / "mod.rs", "let (store, degraded) = ConfigStore::open();",
                'let (store, degraded) = (ConfigStore::open_at(PathBuf::from(std::env::var_os("TY_TEST_ROOT").unwrap())).unwrap(), None);')
        replace(gui / "lib.rs", "mod controller;", "mod controller;\npub use controller::probe::run as run_probe;")
        replace(ctrl / "transfers.rs", "    fn progress_callback(", "    pub(super) fn progress_callback(")
        shutil.copyfile(HERE / "probe.rs", ctrl / "probe.rs")
        (ctrl / "probe").mkdir()
        shutil.copyfile(HERE / "native.rs", ctrl / "probe/native.rs")
        adapt_probe(gui, root / "crates/tianyi-core/src")
        path = ctrl / "files.rs"
        original = path.read_text(encoding="utf8")
        with path.open("a", encoding="utf8") as out:
            out.write("\nimpl Controller { pub(super) fn bench_rows(&self, files: Vec<FileObject>) {\n")
            if "fn install_rows(" in original:
                out.write("self.install_rows(files, false);\n")
            else:
                out.write("*lock_or_recover(&self.dir_rows) = files.clone();\n"
                          "*lock_or_recover(&self.visible_rows) = files.clone();\n"
                          "self.retain_selection(&files); self.push_rows(&files);\n")
            out.write("}\n"
                      "pub(super) async fn bench_preview(&self, client:&TianyiClient, url:&str, name:&str, "
                      "_root:&std::path::Path) -> anyhow::Result<PathBuf> {\n")
            if "fn install_rows(" in original:
                out.write("download_preview(client.http_client(), url, name, _root).await\n")
            else:
                out.write("self.download_preview(client, url, name).await\n")
            out.write("}}\n")
        (gui / "bin").mkdir(exist_ok=True)
        (gui / "bin/ty-ui-probe.rs").write_text("fn main() { tianyi_gui::run_probe().unwrap(); }\n")
        env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_PROFILE_RELEASE_LTO="false",
                   CARGO_PROFILE_RELEASE_CODEGEN_UNITS="16")
        subprocess.run(["cargo", "build", "--release", "--locked", "-p", "tianyi-gui",
                        "--bin", "ty-ui-probe"], cwd=root, env=env, check=True)
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(target / "release/ty-ui-probe.exe", dest)


class Fixture(http.server.BaseHTTPRequestHandler):
    chunk = bytes(range(256)) * 1024
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        size = int(self.path.strip("/")) << 20
        first, last = 0, size - 1
        if "Range" in self.headers:
            first, last = map(int, self.headers["Range"].removeprefix("bytes=").split("-"))
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {first}-{last}/{size}")
        else:
            self.send_response(200)
        n = last - first + 1
        self.send_header("Content-Length", str(n))
        self.end_headers()
        while n:
            block = self.chunk[:n]
            self.wfile.write(block)
            n -= len(block)


def record(exe, args, server, case, trial):
    with tempfile.TemporaryDirectory() as temp:
        env = dict(os.environ, TY_IDLE_SECONDS=str(args.idle), TY_TEST_ROOT=temp,
                   TY_TEST_URL=f"http://127.0.0.1:{server.server_port}", TEMP=temp, TMP=temp,
                   NO_PROXY="localhost,127.0.0.1", no_proxy="localhost,127.0.0.1")
        events = []
        samples = []
        with subprocess.Popen([str(exe), case], stdout=subprocess.PIPE, text=True, env=env) as child:
            proc = psutil.Process(child.pid)
            start = time.perf_counter()

            def listen():
                for line in child.stdout:
                    events.append((time.perf_counter() - start, line.strip()))

            reader = threading.Thread(target=listen)
            reader.start()
            while child.poll() is None:
                if case == "native" and time.perf_counter() - start > 2 * args.idle + 45:
                    child.kill()
                    break
                try:
                    m = proc.memory_info()
                    samples.append((time.perf_counter() - start, m.private, m.rss))
                except psutil.NoSuchProcess:
                    break
                time.sleep(0.005)
            reader.join()
            if child.wait() or not any(line.startswith("time elapsed") for _, line in events):
                raise RuntimeError(f"Probe did not finish {case}")
        file = exe.parent / f"{case}-{trial}.csv"
        with file.open("w", newline="") as f:
            writer = csv.writer(f)
            writer.writerow(("seconds", "event", "private", "working_set"))
            for row in sorted(samples + events, key=lambda v: v[0]):
                if len(row) == 2:
                    writer.writerow((*row, "", ""))
                else:
                    writer.writerow((row[0], "", *row[1:]))
        print(file, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=ROOT)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--compare-with", type=Path,
                        help="Directory containing an already built baseline probe. "
                             "Run pairs in alternating order; results go next to each probe.")
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--idle", type=int, default=60)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--cases", nargs="+", choices=CASES + ["native"], default=CASES)
    args = parser.parse_args()
    exe = args.output.resolve() / "ty-ui-probe.exe"
    if not args.skip_build:
        build(args.source.resolve(), exe)
    if args.build_only:
        return
    probes = [exe]
    if args.compare_with:
        other = args.compare_with.resolve() / exe.name
        if not other.is_file() or other == exe:
            parser.error("Provide a separate directory containing a baseline probe")
        probes.insert(0, other)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for trial in range(1, args.rounds + 1):
                for case in args.cases:
                    for probe in probes:
                        record(probe, args, server, case, trial)
                probes.reverse()
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
