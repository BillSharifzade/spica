//! The real binary: exit codes, safety rules, output files.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::path::PathBuf;
use std::process::{Command, Output};

use spica::demo::{Delay, Demo, DemoConfig};
use tokio::net::TcpListener;

fn spica(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spica")).args(args).output().unwrap()
}

fn tmp(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

async fn demo(delay: Delay) -> Demo {
    Demo::start(TcpListener::bind("127.0.0.1:0").await.unwrap(), DemoConfig { delay, ..DemoConfig::default() })
}

fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> impl std::future::Future<Output = T> {
    async move { tokio::task::spawn_blocking(f).await.unwrap() }
}

#[test]
fn a_remote_target_is_refused_without_the_flag() {
    let out = spica(&["run", "http://192.0.2.1:9/", "--rate", "1", "--duration", "1s", "--no-tui"]);
    assert_eq!(out.status.code(), Some(2));
    let err = text(&out.stderr);
    assert!(err.contains("--allow-remote") && err.contains("permission"), "{err}");
}

#[test]
fn a_remote_target_with_the_flag_still_has_a_rate_ceiling() {
    let out = spica(&["run", "http://192.0.2.1:9/", "--rate", "5000", "--duration", "1s", "--allow-remote", "--no-tui"]);
    assert_eq!(out.status.code(), Some(2));
    let err = text(&out.stderr);
    assert!(err.contains("ceiling"), "{err}");
}

#[test]
fn closed_loop_is_refused_for_remote_targets() {
    let out = spica(&["run", "http://192.0.2.1:9/", "--closed", "--allow-remote", "--no-tui"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("loopback"));
}

#[test]
fn usage_errors_exit_with_2() {
    assert_eq!(spica(&["run", "http://127.0.0.1:9/"]).status.code(), Some(2), "no load given");
    assert_eq!(spica(&["run", "--rate", "5"]).status.code(), Some(2), "no target");
    assert_eq!(spica(&["run", "http://127.0.0.1:9/", "--rate", "5", "--assert", "p99 ~ 3"]).status.code(), Some(2));
    assert_eq!(spica(&["run", "-s", "/nonexistent.toml"]).status.code(), Some(2));
    assert_eq!(spica(&["serve", "--addr", "0.0.0.0:9"]).status.code(), Some(2), "the demo server is loopback only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passing_and_failing_assertions_set_the_exit_code() {
    let server = demo(Delay::Fixed(std::time::Duration::from_millis(20))).await;
    let url = format!("http://{}/", server.addr);
    let pass = {
        let url = url.clone();
        blocking(move || {
            spica(&[
                "run",
                &url,
                "--rate",
                "50",
                "--duration",
                "2s",
                "--no-tui",
                "--quiet",
                "--lag-limit",
                "250ms",
                "--assert",
                "p99 < 1s",
                "--assert",
                "errors < 1%",
            ])
        })
        .await
    };
    assert_eq!(pass.status.code(), Some(0), "{}", text(&pass.stdout));
    assert!(text(&pass.stdout).contains("pass  p99 < 1s"));

    let fail = blocking(move || {
        spica(&["run", &url, "--rate", "50", "--duration", "2s", "--no-tui", "--quiet", "--lag-limit", "250ms", "--assert", "p50 < 1ms"])
    })
    .await;
    assert_eq!(fail.status.code(), Some(1), "{}", text(&fail.stdout));
    assert!(text(&fail.stdout).contains("FAIL"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn json_and_html_reports_are_written() {
    let server = demo(Delay::Fixed(std::time::Duration::from_millis(5))).await;
    let url = format!("http://{}/", server.addr);
    let (json, html, svg) = (tmp("r.json"), tmp("r.html"), tmp("r.svg"));
    let (j, h, s) = (json.clone(), html.clone(), svg.clone());
    let out = blocking(move || {
        spica(&[
            "run",
            &url,
            "--shape",
            "ramp:20..80",
            "--duration",
            "2s",
            "--no-tui",
            "--quiet",
            "--lag-limit",
            "250ms",
            "--json",
            j.to_str().unwrap(),
            "--html",
            h.to_str().unwrap(),
            "--svg",
            s.to_str().unwrap(),
        ])
    })
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));

    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    assert_eq!(v["mode"], "open-loop");
    assert_eq!(v["requests"]["total"], 100);
    assert_eq!(v["requests"]["ok"], 100);
    assert_eq!(v["reliable"], true);
    assert!(v["latency_us"]["p99"].as_u64().unwrap() >= 5_000);
    assert!(v["intervals"].as_array().unwrap().len() > 5);
    assert!(v["mode_explained"].as_str().unwrap().contains("Open loop"));

    let page = std::fs::read_to_string(&html).unwrap();
    assert!(page.contains("<canvas") && page.contains("\"requests\":{\"total\":100"));
    assert!(!page.contains("src=\"") && !page.contains("<link"), "the report must not load anything");
    assert!(std::fs::read_to_string(&svg).unwrap().starts_with("<svg"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_loop_output_explains_itself() {
    let server = demo(Delay::Fixed(std::time::Duration::ZERO)).await;
    let url = format!("http://{}/", server.addr);
    let out = blocking(move || spica(&["run", &url, "--closed", "--duration", "1s", "--connections", "4", "--no-tui", "--quiet"])).await;
    let s = text(&out.stdout);
    assert!(s.contains("closed-loop") && s.contains("coordinated omission"), "{s}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scenario_file_drives_a_run() {
    let server = demo(Delay::Fixed(std::time::Duration::ZERO)).await;
    let file = tmp("scenario.toml");
    std::fs::write(
        &file,
        format!(
            "name = \"smoke\"\ntarget = \"http://{}/\"\nconnections = 4\nassert = [\"errors < 1%\"]\n[[stage]]\nrate = 50\nfor = \"1s\"\n[[stage]]\nfrom = 50\nto = 100\nfor = \"1s\"\n",
            server.addr
        ),
    )
    .unwrap();
    let f = file.clone();
    let out = blocking(move || spica(&["run", "-s", f.to_str().unwrap(), "--no-tui", "--quiet", "--lag-limit", "250ms"])).await;
    let s = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{s}{}", text(&out.stderr));
    assert!(s.contains("scenario   smoke") && s.contains("125 sent"), "{s}");
}
