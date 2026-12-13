use std::{env, fs, path::PathBuf, process::Command, time::Instant};

#[test]
#[ignore]
fn benchmark_index_and_refresh_latency() {
    let dir = env::temp_dir().join(format!("agy-fts-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let agy_root = dir.join("agy");
    for i in 0..200 {
        let logs = agy_root
            .join("brain")
            .join(format!("conv-{i:04}"))
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        let body = format!(
            "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-13T07:00:00Z\",\"content\":\"<USER_REQUEST>\\nbenchmark query {i} 검색기능 테스트\\n</USER_REQUEST>\"}}\n\
             {{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-13T07:00:01Z\",\"content\":\"reply {i}\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"echo item-{i}\"}}}}]}}\n\
             {{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"exit_code\":0,\"created_at\":\"2026-12-13T07:00:02Z\",\"content\":\"Created At: 2026-12-13T16:00:01+09:00\\nCompleted At: 2026-12-13T16:00:02+09:00\\nCommand exited with code 0.\\n\\nCommand output:\\nitem-{i}\\n\"}}\n"
        );
        fs::write(logs.join("transcript_full.jsonl"), body).unwrap();
    }
    let db = PathBuf::from(&dir).join("bench.sqlite3");
    let bin = env!("CARGO_BIN_EXE_select-agy-session");

    let start = Instant::now();
    let status = Command::new(bin)
        .args([
            "index",
            "--sessions-root",
            agy_root.to_str().unwrap(),
            "--output",
            db.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let build_ms = start.elapsed().as_millis();

    let start = Instant::now();
    let status = Command::new(bin)
        .args([
            "index",
            "--sessions-root",
            agy_root.to_str().unwrap(),
            "--output",
            db.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let refresh_ms = start.elapsed().as_millis();

    eprintln!("200 sessions: initial={build_ms}ms, incremental={refresh_ms}ms");
    let _ = fs::remove_dir_all(&dir);
}
