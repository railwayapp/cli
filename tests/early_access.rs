//! Run the real CLI outside a linked project with an isolated login.
#![cfg(all(unix, debug_assertions))]

use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{convert::Infallible, process::Output};
use tokio::{net::TcpListener, process::Command};

async fn run(
    args: &[&str],
    login: bool,
    change: Option<(&'static str, &'static str)>,
    refuse: bool,
) -> Output {
    let home = tempfile::tempdir().unwrap();
    if login {
        std::fs::create_dir(home.path().join(".railway")).unwrap();
        std::fs::write(
            home.path().join(".railway/config.json"),
            r#"{"projects":{},"user":{"token":"personal"}}"#,
        )
        .unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/graphql/v2", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service_fn(|request: Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let doc: Value =
                        serde_json::from_slice(&body.collect().await.unwrap().to_bytes()).unwrap();
                    let response = if doc["query"].as_str().unwrap().contains("mutation") {
                        if refuse {
                            json!({"errors":[{"message":"Controlled by rollout"}]})
                        } else {
                            json!({"data":{"success":true}})
                        }
                    } else {
                        json!({"data":{"me":{"featureFlags":["PRIORITY_BOARDING","RAILQL","STAFF_ONLY"]}}})
                    };
                    tx.send((parts.headers, doc)).unwrap();
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(response.to_string()))))
                }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_railway"))
        .env_clear()
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("RAILWAY_BACKBOARD_URL", url)
        .env("RAILWAY_TOKEN", "project")
        .env("RAILWAY_NO_AUTO_UPDATE", "1")
        .env("DO_NOT_TRACK", "1")
        .arg("early-access")
        .args(args)
        .arg("--json")
        .output()
        .await
        .unwrap();
    server.abort();
    let mut next = || {
        let (headers, doc) = rx.try_recv().unwrap_or_else(|_| panic!("{output:?}"));
        assert_eq!(headers["authorization"], "Bearer personal");
        assert!(!headers.contains_key("project-access-token"));
        assert!(headers["x-source"].to_str().unwrap().starts_with("CLI "));
        doc
    };
    if let Some((operation, flag)) = change {
        let doc = next();
        assert!(doc["query"].as_str().unwrap().contains(operation));
        assert_eq!(doc["variables"], json!({"input":{"flag":flag}}));
    }
    if output.status.success() {
        assert!(
            next()["query"]
                .as_str()
                .unwrap()
                .contains("me { featureFlags }")
        );
    }
    assert!(rx.try_recv().is_err());
    output
}

#[tokio::test]
async fn account_commands_ignore_project_token_and_report_effective_access() {
    for (args, change) in [
        (&[][..], None),
        (&["list"], None),
        (&["join"], Some(("featureFlagAdd", "PRIORITY_BOARDING"))),
        (&["leave"], Some(("featureFlagRemove", "PRIORITY_BOARDING"))),
        (&["enable", "RAILQL"], Some(("featureFlagAdd", "RAILQL"))),
        (
            &["disable", "RAILQL"],
            Some(("featureFlagRemove", "RAILQL")),
        ),
    ] {
        let output = run(args, true, change, false).await;
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["enrolled"], true);
        let features = result["features"].as_array().unwrap();
        assert!(features.contains(&json!({"flag":"RAILQL","enabled":true})));
        assert!(features.contains(&json!({"flag":"TRACING","enabled":false})));
        assert!(!features.iter().any(|f| f["flag"] == "STAFF_ONLY"));
    }
}

#[tokio::test]
async fn rejects_project_only_auth_and_invalid_flags_before_sending() {
    assert!(!run(&["join"], false, None, false).await.status.success());
    for flag in ["STAFF_ONLY", "PRIORITY_BOARDING", "my-app-flag"] {
        assert!(
            !run(&["enable", flag], true, None, false)
                .await
                .status
                .success()
        );
    }
}

#[tokio::test]
async fn reports_rollout_refusal() {
    let output = run(
        &["disable", "RAILQL"],
        true,
        Some(("featureFlagRemove", "RAILQL")),
        true,
    )
    .await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Controlled by rollout"),
        "{output:?}"
    );
}
