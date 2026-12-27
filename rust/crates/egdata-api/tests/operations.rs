//! Exercise the public administrative binaries with disposable services.
use std::path::Path;
use std::process::{Command, Output};

use chrono::{DateTime, Utc};
use egdata_infra::redis_store::SUMMARY_PREFIX;
use redis::AsyncCommands;
use serde_json::{Value, json};

#[test]
fn contract_binary_checks_the_documents_and_reports_invalid_invocations() {
    let binary = env!("CARGO_BIN_EXE_generate-openapi");
    let result = Command::new(binary)
        .args(["--check", "--require-handlers"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("177/177")
    );
    let invalid = Command::new(binary).arg("--unknown-flag").output().unwrap();
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8(invalid.stderr)
            .unwrap()
            .contains("--unknown-flag")
    );
}

fn cli(args: &[&str]) -> Output {
    let cert = std::env::var("EGDATA_TEST_MONGO_CERT").unwrap();
    let redis = url::Url::parse(&std::env::var("EGDATA_TEST_REDIS").unwrap()).unwrap();
    assert_eq!(redis.host_str(), Some("127.0.0.1"));
    let mut command = Command::new(env!("CARGO_BIN_EXE_egdata-api"));
    command.arg("anti-abuse-ops");
    command.env_clear();
    for key in [
        "PATH",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
        "LLVM_PROFILE_FILE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .current_dir(Path::new(&cert).parent().unwrap())
        .env("ANTI_ABUSE_MODE", "observe")
        .env("ANTI_ABUSE_REDIS_HOST", redis.host_str().unwrap())
        .env("ANTI_ABUSE_REDIS_PORT", redis.port().unwrap().to_string())
        .args(args)
        .output()
        .unwrap()
}

fn run_json(args: &[&str]) -> Value {
    let result = cli(args);
    assert!(
        result.status.success(),
        "CLI failed for {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut parsed: Value = serde_json::from_slice(&result.stdout).unwrap();
    if let Some(time) = parsed
        .as_object_mut()
        .and_then(|obj| obj.remove("observedAt"))
    {
        let instant = DateTime::parse_from_rfc3339(time.as_str().unwrap()).unwrap();
        assert!((Utc::now() - instant.to_utc()).num_seconds().abs() < 30);
    }
    parsed
}

#[tokio::test]
#[ignore = "requires the disposable Redis stack"]
async fn administrative_commands_operate_on_shared_redis() {
    let url = std::env::var("EGDATA_TEST_REDIS").unwrap();
    let mut conn = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    // Use the previous complete minute so commands straddle minute boundaries safely.
    let bucket = Utc::now().timestamp() / 60 - 1;
    let _: () = conn
        .hset_multiple(
            format!("{SUMMARY_PREFIX}{bucket}"),
            &[
                ("observe|GET|z-last|200|requests", 2),
                ("observe|GET|a-first|200|requests", 1),
                ("observe|GET|z-last|200|bodyBytes", 88),
                ("observe|GET|a-first|200|bodyBytes", 88),
                ("__duplicate", 1),
            ],
        )
        .await
        .unwrap();
    let report = run_json(&["report", "--minutes", "31"]);
    assert_eq!(report["totals"]["requests"], 3);
    assert_eq!(report["routes"][0]["group"], "observe|GET|z-last|200");
    assert_eq!(report["routes"][1]["group"], "observe|GET|a-first|200");
    let cohorts = run_json(&["cohorts"]);
    assert!(cohorts.is_object());
    assert_eq!(run_json(&["status"])["trial"], Value::Null);

    let fingerprint = "f".repeat(64);
    let start = [
        "start-trial",
        "--id",
        "fixture",
        "--fingerprint",
        &fingerprint,
        "--seconds",
        "60",
    ];
    let started = run_json(&start);
    assert_eq!(started["started"], "fixture");
    assert_eq!(started["route"], "offer-details");
    assert!(!cli(&start).status.success());
    assert_eq!(run_json(&["status"])["trial"]["fingerprints"], 1);
    assert_eq!(
        run_json(&["stop-trial", "--id", "different"])["stopped"],
        false
    );
    assert_eq!(
        run_json(&["stop-trial", "--id", "fixture"])["stopped"],
        true
    );
    assert_eq!(
        run_json(&["status"]),
        json!({"mode":"observe","canaries":false,"trial":null})
    );
}
