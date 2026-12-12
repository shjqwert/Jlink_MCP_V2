//! Isolated owner of the J-Link DLL, probe session, and active capture state.

use std::{env, time::Instant};

use jlink_worker::{WorkerOptions, run_worker};

fn main() {
    if env::args_os().len() == 2
        && env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "--device-report")
    {
        match jlink_worker::device_report(std::io::stdin().lock()) {
            Ok(report) => println!("{report}"),
            Err(error) => {
                println!("{}", serde_json::json!({"error":error}));
                std::process::exit(1);
            }
        }
        return;
    }
    let started = Instant::now();
    eprintln!(
        "event=stage_timing process=jlink-worker stage=process_startup elapsed_us={}",
        started.elapsed().as_micros()
    );
    let result =
        WorkerOptions::parse(env::args_os().skip(1)).and_then(|options| run_worker(&options));
    if let Err(error) = result {
        eprintln!("Worker 启动失败：{error}");
        std::process::exit(1);
    }
}
