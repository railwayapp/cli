//! The `/v1` door: the engine's routes by method and path. Every request here is answered by the same handler as
//! the older POST spelling beside it (`http::handle`), with the same reply body.
//!
//! - A GET's query is read into a typed struct (a wrong type is a 400 that names the key) and never passes through
//!   the reply cache.
//! - A write carries its body as JSON. Its `Idempotency-Key` header keys the reply cache: a write asked again under
//!   the same key is answered from its first asking, never carried out twice.
//! - `/v1/machine/*` and `/v1/upward/*` answer 409 when the engine was started without `--machine-id`.
//! - `GET /v1` says who the engine is, the API it speaks and its features.

use std::sync::Arc;

use http_body_util::BodyExt;
use hyper::{Method, Request, body::Body};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use serde_with::{DisplayFromStr, serde_as};

use super::Ctx;
use super::http::{
    MAX_BODY, Resp, attach, handle_in_order, identity, json_response, written_order,
};
use crate::commands::stack_engine::base::json::Json;

/// What a `/v1` request becomes: an answer of its own, or a route of the older door with its body.
#[cfg_attr(test, derive(Debug))]
enum Call {
    Identity,
    PlanSource,
    Attach,
    /// A run read back by name: answered only when that run exists (a read starts nothing).
    RunRead {
        name: String,
        body: Value,
    },
    Route {
        route: &'static str,
        body: Value,
        write: bool,
    },
}

/// One request on the `/v1` door.
pub async fn respond<B>(ctx: Arc<Ctx>, request: Request<B>) -> Resp
where
    B: Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let query = request.uri().query().unwrap_or("").to_string();
    let key = request
        .headers()
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let segments: Vec<String> = path
        .trim_start_matches("/v1")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decoded)
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    // The machine's own operations and the upward channel act for the machine the engine was started as: without
    // `--machine-id` they are refused, saying what is missing.
    if matches!(segments.first(), Some(&"machine") | Some(&"upward")) && ctx.machine.is_none() {
        ctx.doors.v1_no_route();
        return json_response(
            409,
            &json!({ "error": format!("{path} needs the engine started with --machine-id") }),
        );
    }
    // The body as sent, for the one route that reads it in its written order (`http::written_order`).
    let mut raw = hyper::body::Bytes::new();
    let written = if method == Method::GET {
        Value::Object(Map::new())
    } else {
        match http_body_util::Limited::new(request.into_body(), MAX_BODY)
            .collect()
            .await
        {
            Ok(collected) => {
                let bytes = collected.to_bytes();
                raw = bytes.clone();
                match serde_json::from_slice::<Value>(&bytes) {
                    _ if bytes.is_empty() => json!({}),
                    Ok(Value::Object(body)) => Value::Object(body),
                    Ok(_) | Err(_) => {
                        return json_response(
                            400,
                            &json!({ "error": "the request's body is not a JSON object" }),
                        );
                    }
                }
            }
            Err(error) if error.is::<http_body_util::LengthLimitError>() => {
                return json_response(
                    413,
                    &json!({ "error": format!("the request's body is larger than {} MiB", MAX_BODY >> 20) }),
                );
            }
            Err(_) => json!({}),
        }
    };
    let call = match call_of(&method, &segments, &query, written) {
        Ok(Some(call)) => call,
        Ok(None) => return unknown(&ctx, &path),
        Err(refused) => return json_response(400, &json!({ "error": refused })),
    };
    match call {
        Call::Identity => {
            let mut said = identity(&ctx);
            if let Value::Object(said) = &mut said {
                said.insert("api".into(), json!(API));
                said.insert("features".into(), json!(super::ENGINE_FEATURES));
                said.insert("doors".into(), ctx.doors.said());
            }
            json_response(200, &said)
        }
        Call::PlanSource => json_response(
            200,
            &super::railway_file::source_said(&ctx.paths.project, &ctx.paths.state),
        ),
        Call::Attach => attach(&ctx),
        Call::RunRead { name, body } => {
            let known = crate::commands::stack_engine::names::safe_id(&name).is_some_and(|safe| {
                crate::commands::stack_engine::run::run_dir(&ctx.paths.work, &safe).exists()
            });
            if !known {
                return json_response(404, &json!({ "error": format!("no run is named {name}") }));
            }
            answer(&ctx, "/run", body, None, None).await
        }
        Call::Route { route, body, write } => {
            let order = written_order(route, &raw);
            answer(&ctx, route, body, order, if write { key } else { None }).await
        }
    }
}

/// The older door's handler for `route`, carried out to its end whether or not the caller is still there.
async fn answer(
    ctx: &Arc<Ctx>,
    route: &'static str,
    body: Value,
    order: Option<Json>,
    id: Option<String>,
) -> Resp {
    let answered = {
        let ctx = ctx.clone();
        tokio::spawn(async move { handle_in_order(&ctx, route.to_string(), body, order, id).await })
            .await
    };
    match answered {
        Ok(reply) => json_response(reply.status, &reply.body),
        Err(_) => json_response(
            500,
            &json!({ "ok": false, "error": "the request's handler ended without an answer" }),
        ),
    }
}

/// The API the door speaks, as `GET /v1` and `--version-json` say it.
pub const API: &str = "v1";

fn unknown(ctx: &Ctx, path: &str) -> Resp {
    ctx.doors.v1_no_route();
    json_response(404, &json!({ "error": format!("no route {path}") }))
}

/// The call a method and path make, `None` for no route, or why the query does not read.
fn call_of(
    method: &Method,
    segments: &[&str],
    query: &str,
    written: Value,
) -> Result<Option<Call>, String> {
    let route = |route: &'static str, body: Value| {
        Ok(Some(Call::Route {
            route,
            body,
            write: *method != Method::GET,
        }))
    };
    let with = |mut body: Value, fields: Value| {
        if let (Value::Object(body), Value::Object(fields)) = (&mut body, fields) {
            body.extend(fields);
        }
        body
    };
    let get = *method == Method::GET;
    match (method.as_str(), segments) {
        ("GET", []) => Ok(Some(Call::Identity)),
        ("GET", ["plan", "source"]) => Ok(Some(Call::PlanSource)),
        // An empty body starts every service the Railway file describes (`{}` on the older door reads the job).
        ("POST", ["up"]) if written.as_object().is_some_and(Map::is_empty) => {
            route("/plan/up", json!({ "services": [] }))
        }
        ("POST", ["up"]) => route("/plan/up", written),
        ("GET", ["up"]) => route("/plan/up", json!({})),
        ("GET", ["status"]) => route("/state", read::<StatusQuery>(query)?),
        ("GET", ["services", service, "logs"]) => route(
            "/logs",
            with(read::<LogsQuery>(query)?, json!({ "service": service })),
        ),
        ("POST", ["down"]) => route("/down", written),
        ("POST", ["start"]) => route("/services-up", written),
        ("GET", ["dev"]) => route("/dev", json!({})),
        ("GET", ["services", service, "dev"]) => route("/dev", json!({ "service": service })),
        ("PUT", ["services", service, "dev"]) => {
            route("/dev", with(written, json!({ "service": service })))
        }
        ("PATCH", ["files"]) => route("/edit", written),
        ("POST", ["runs"]) => route("/run", written),
        ("GET", ["runs", name]) => Ok(Some(Call::RunRead {
            name: name.to_string(),
            body: with(read::<RunQuery>(query)?, json!({ "name": name })),
        })),
        ("POST", ["checks"]) => route("/run", with(written, json!({ "check": true }))),
        ("GET", ["checks", id]) => route("/git", json!({ "check": id })),
        ("POST", ["files", "read"]) => route("/read", written),
        ("GET", ["files"]) => route("/list", read::<ListQuery>(query)?),
        ("GET", ["files", rest @ ..]) => {
            let mut file = read::<FileQuery>(query)?;
            if let Value::Object(file) = &mut file {
                file.insert("path".into(), json!(rest.join("/")));
            }
            route("/read", json!({ "files": [file] }))
        }
        ("GET", ["railway-file"]) => route("/railway-file", read::<RailwayFileQuery>(query)?),
        ("GET", ["proposal"]) => route("/propose", read::<ProposalQuery>(query)?),
        ("POST", ["proposal"]) => route("/propose", with(written, json!({ "write": true }))),
        ("GET", ["search"]) => route("/search", read::<SearchQuery>(query)?),
        ("GET", ["git"]) => route("/git", read::<GitQuery>(query)?),
        ("GET", ["wait"]) => route("/wait", read::<WaitQuery>(query)?),
        ("GET", ["machine", "alive"]) => route("/alive", json!({})),
        ("POST", ["machine", "host"]) => route("/host", written),
        ("POST", ["machine", "rebind"]) => route("/rebind", written),
        ("PUT", ["machine", "related"]) => route("/related", written),
        ("POST", ["machine", "adopt-check"]) => route("/adopt-check", written),
        ("POST", ["machine", "pause"]) => route("/seal", written),
        ("POST", ["machine", "resume"]) => route("/unseal", written),
        ("GET", ["upward", "attach"]) => Ok(Some(Call::Attach)),
        ("POST", ["upward"]) => route("/up", written),
        ("POST", ["upward", "reply"]) => route("/up/reply", written),
        _ if get => Ok(None),
        _ => Ok(None),
    }
}

/// A query read into `T`, then written as the older door's body (the same keys, typed).
fn read<T: DeserializeOwned + Serialize>(query: &str) -> Result<Value, String> {
    let mut pairs = Map::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let key = key.into_owned();
        let value = Value::String(value.into_owned());
        match pairs.get_mut(&key) {
            Some(Value::Array(values)) => values.push(value),
            Some(first) => *first = Value::Array(vec![first.take(), value]),
            None => {
                pairs.insert(key, value);
            }
        }
    }
    let typed: T = serde_json::from_value(Value::Object(pairs))
        .map_err(|e| format!("the query does not read: {e}"))?;
    serde_json::to_value(typed).map_err(|e| e.to_string())
}

/// A path segment with its `%XX` escapes decoded (a file path's `/` comes as segments, so `%2F` stays a slash in a
/// name only when sent that way).
fn percent_decoded(segment: &str) -> String {
    percent_encoding::percent_decode_str(segment)
        .decode_utf8_lossy()
        .into_owned()
}

/// A value given once or repeated: a list either way.
fn one_or_many<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(
        Option::<OneOrMany>::deserialize(deserializer)?.map(|given| match given {
            OneOrMany::One(one) => vec![one],
            OneOrMany::Many(many) => many,
        }),
    )
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StatusQuery {
    look: Option<String>,
}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LogsQuery {
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    lines: Option<f64>,
    since: Option<String>,
}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RunQuery {
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    timeout_sec: Option<f64>,
}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    glob: Option<String>,
    path: Option<String>,
}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileQuery {
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    from: Option<f64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    to: Option<f64>,
}

/// No caller sends a query here: any is refused.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RailwayFileQuery {}

#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalQuery {
    asked: Option<String>,
}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SearchQuery {
    pattern: Option<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    globs: Option<Vec<String>>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    context: Option<f64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    max: Option<f64>,
}

/// No caller sends a query here: any is refused.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GitQuery {}

#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WaitQuery {
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    needs: Option<f64>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default)]
    timeout_sec: Option<f64>,
}

#[cfg(test)]
mod tests {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;

    use super::super::testing;
    use super::*;

    async fn ask(ctx: &Arc<Ctx>, method: &str, uri: &str, body: &str) -> (u16, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap();
        let response = super::super::http::respond(ctx.clone(), request).await;
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // `GET /v1` is how a client tells this engine speaks the API: who it is, `api`, its features.
    #[tokio::test]
    async fn get_v1_says_the_api_and_who_the_engine_is() {
        let (_dir, ctx) = testing::ctx();
        let (status, said) = ask(&ctx, "GET", "/v1", "").await;
        assert_eq!(status, 200);
        assert_eq!(said["api"], "v1");
        assert_eq!(said["pid"], json!(std::process::id()));
        assert!(said["features"].as_array().unwrap().contains(&json!("v1")));
    }

    // An unknown path is a 404, and the machine's routes refuse an engine with no machine id; a wrong type in a query
    // is a 400, not a guess.
    #[tokio::test]
    async fn unknown_paths_are_gone_and_a_bad_query_is_refused() {
        let (_dir, ctx) = testing::ctx();
        assert!(ctx.machine.is_none());
        let (status, _) = ask(&ctx, "GET", "/v1/nowhere/alive", "").await;
        assert_eq!(status, 404);
        let (status, _) = ask(&ctx, "GET", "/v1/machine/alive", "").await;
        assert_eq!(status, 409);
        let (status, said) = ask(&ctx, "GET", "/v1/git?diff=maybe", "").await;
        assert_eq!(status, 400, "{said}");
        let (status, said) = ask(&ctx, "GET", "/v1/status", "").await;
        assert_eq!(status, 200, "{said}");
        assert!(said["where"].is_object());
    }

    // The machine's operations and the upward channel are refused, saying why, by an engine started with no
    // `--machine-id`; each names the same route as its earlier spelling.
    #[tokio::test]
    async fn machine_routes_need_a_machine_id_and_name_the_same_routes() {
        let (_dir, ctx) = testing::ctx();
        for (method, uri) in [
            ("GET", "/v1/machine/alive"),
            ("POST", "/v1/machine/rebind"),
            ("POST", "/v1/machine/pause"),
            ("GET", "/v1/upward/attach"),
            ("POST", "/v1/upward"),
        ] {
            let (status, said) = ask(&ctx, method, uri, "{}").await;
            assert_eq!(status, 409, "{uri}: {said}");
            assert!(
                said["error"].as_str().unwrap().contains("--machine-id"),
                "{said}"
            );
        }
        let call = |method: &str, path: &[&str]| {
            format!(
                "{:?}",
                call_of(&method.parse().unwrap(), path, "", json!({ "a": 1 })).unwrap()
            )
        };
        // Each names the engine's own route for the operation; the earlier spellings are gone.
        for (method, path, route) in [
            ("GET", &["machine", "alive"][..], "\"/alive\""),
            ("POST", &["machine", "host"], "\"/host\""),
            ("POST", &["machine", "rebind"], "\"/rebind\""),
            ("PUT", &["machine", "related"], "\"/related\""),
            ("POST", &["machine", "adopt-check"], "\"/adopt-check\""),
            ("POST", &["machine", "pause"], "\"/seal\""),
            ("POST", &["machine", "resume"], "\"/unseal\""),
            ("POST", &["upward"], "\"/up\""),
            ("POST", &["upward", "reply"], "\"/up/reply\""),
        ] {
            assert!(call(method, path).contains(route), "{path:?}");
        }
        assert_eq!(call("GET", &["upward", "attach"]), "Some(Attach)");
    }

    // Both doors carry a `/plan/up` body in the order it was written (the older door's `/plan/up`, and `POST /v1/up`,
    // which is that route): the whole body, and so a document under `plan` too; no other route carries one.
    #[test]
    fn a_plan_up_body_is_carried_in_the_order_it_was_written() {
        let keys = |json: &Json| {
            json.as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        let text = br#"{"version": 1, "snapshot": {"zeta": 1, "alpha": 2}, "options": {}}"#;
        let order = written_order("/plan/up", text).unwrap();
        assert_eq!(keys(&order), ["version", "snapshot", "options"]);
        assert_eq!(keys(&order["snapshot"]), ["zeta", "alpha"]);
        let wrapped = br#"{"wait": true, "plan": {"zeta": 1, "alpha": 2}}"#;
        let order = written_order("/plan/up", wrapped).unwrap();
        assert_eq!(keys(order.get("plan").unwrap()), ["zeta", "alpha"]);
        let Ok(Some(Call::Route { route, .. })) = call_of(
            &Method::POST,
            &["up"],
            "",
            serde_json::from_slice(text).unwrap(),
        ) else {
            panic!("POST /v1/up is a route");
        };
        assert_eq!(
            keys(&written_order(route, text).unwrap()),
            ["version", "snapshot", "options"]
        );
        assert!(written_order("/edit", text).is_none());
        assert!(written_order("/plan/up", b"").is_none());
    }

    // A run read back by name starts nothing: a name with no run is a 404.
    #[tokio::test]
    async fn a_run_read_by_a_name_with_no_run_is_404() {
        let (_dir, ctx) = testing::ctx();
        let (status, said) = ask(&ctx, "GET", "/v1/runs/nothing-here", "").await;
        assert_eq!(status, 404, "{said}");
        assert!(!ctx.paths.work.join("runs/nothing-here").exists());
    }
}
