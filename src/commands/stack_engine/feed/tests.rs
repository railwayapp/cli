//! Tests of the feed.

use super::*;
use std::collections::BTreeSet;

/// A document's fields, read and written by name.
pub(crate) trait Fields {
    fn str(&self, key: &str) -> Option<&str>;
    fn num(&self, key: &str) -> Option<f64>;
    fn obj(&self, key: &str) -> Option<&Obj>;
    fn arr(&self, key: &str) -> Option<&Vec<Json>>;
    fn has(&self, key: &str) -> bool;
    /// `key` set to `value`: in place when it is there, else last.
    fn set(&mut self, key: &str, value: impl Into<Json>);
    fn with(self, key: &str, value: impl Into<Json>) -> Self;
}

impl Fields for Obj {
    fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Json::as_str)
    }
    fn num(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Json::as_f64)
    }
    fn obj(&self, key: &str) -> Option<&Obj> {
        self.get(key).and_then(Json::as_object)
    }
    fn arr(&self, key: &str) -> Option<&Vec<Json>> {
        self.get(key).and_then(Json::as_array)
    }
    fn has(&self, key: &str) -> bool {
        self.contains_key(key)
    }
    fn set(&mut self, key: &str, value: impl Into<Json>) {
        self.insert(key.to_string(), value.into());
    }
    fn with(mut self, key: &str, value: impl Into<Json>) -> Self {
        self.set(key, value);
        self
    }
}

/// What a value is read as beside its own fields.
pub(crate) trait Values: Sized {
    fn parse(text: &str) -> Result<Self, serde_json::Error>;
    fn as_obj(&self) -> Option<&Obj>;
    fn as_arr(&self) -> Option<&Vec<Json>>;
    /// The value as one line of JSON.
    fn stringify(&self) -> String;
}

impl Values for Json {
    fn parse(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
    fn as_obj(&self) -> Option<&Obj> {
        self.as_object()
    }
    fn as_arr(&self) -> Option<&Vec<Json>> {
        self.as_array()
    }
    fn stringify(&self) -> String {
        // Writing a `Value` to a string does not fail.
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The facts of a document that says them (`{ <key>: { cron, builds, runsOnce } }`); a key that does not read has none.
fn facts_from(json: Option<&Obj>) -> BTreeMap<String, Facts> {
    json.into_iter()
        .flatten()
        .filter_map(|(key, v)| Some((key.clone(), Facts::deserialize(v).ok()?)))
        .collect()
}

/// A typed document as its readers read it: by field.
fn obj_of(value: impl serde::Serialize) -> Obj {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// The state feed's `changes` block, by field.
fn changes_summary(state_dir: &Path) -> Option<Obj> {
    super::changes_summary(state_dir).map(obj_of)
}

/// The public changes document of a full one, by field.
fn public_changes(doc: &Obj) -> Obj {
    obj_of(super::public_changes(
        &serde_json::from_value(Json::Object(doc.clone())).unwrap(),
    ))
}

/// A typed document read from a test's object.
fn typed<T: serde::de::DeserializeOwned>(doc: &Obj) -> T {
    serde_json::from_value(Json::Object(doc.clone())).expect("the test's document reads")
}

/// `out` by field, without the fields the test's document did not give and the call left at their default.
fn shown<T: serde::Serialize + Default>(out: T, given: &Obj) -> Obj {
    let blank = obj_of(T::default());
    obj_of(out)
        .into_iter()
        .filter(|(key, value)| given.contains_key(key) || blank.get(key) != Some(value))
        .collect()
}

fn with_runtime(
    doc: &Obj,
    facts: &BTreeMap<String, Facts>,
    containers: &[Container],
    phase: &str,
    now: i64,
    rt: &Runtime,
) -> Obj {
    shown(
        super::with_runtime(&typed(doc), facts, containers, phase, now, rt),
        doc,
    )
}

fn with_related(doc: &Obj, root: &Path) -> Obj {
    shown(super::with_related(&typed(doc), root), doc)
}

fn related_of(root: &Path) -> Option<Vec<Json>> {
    super::related_of(root).map(|rows| rows.into_iter().map(|r| Json::Object(obj_of(r))).collect())
}

fn public_feed(doc: &Obj) -> Obj {
    shown(super::public_feed(&typed(doc)), doc)
}

fn serialize(doc: &Obj, secrets: &[String]) -> String {
    super::serialize(&typed(doc), secrets)
}

fn serialize_public(doc: &Obj, secrets: &[String]) -> String {
    super::serialize_public(&typed(doc), secrets)
}

/// A service's state and detail as `service_state` says them, by field.
fn service_state(
    service: &Obj,
    facts: Option<&Facts>,
    mine: &[&Container],
    phase: &str,
    build: Option<&Build>,
    said_stage: Option<&str>,
) -> Obj {
    let said = super::service_state(&typed(service), facts, mine, phase, build, said_stage);
    let mut out = Obj::new().with("state", said.state);
    if let Some(detail) = said.detail {
        out.set("detail", detail);
    }
    out
}

const CONTRACT_FEED_TEXT: &str = include_str!("../feed_fixtures/contract-feed.json");
const CONTRACT_CONTAINERS: &str = include_str!("../feed_fixtures/contract-containers.json");
const DASHBOARD: &str = include_str!("../feed_fixtures/dashboard-demo-feed.json");
const SCENARIOS_TEXT: &str = include_str!("../feed_fixtures/runtime-scenarios.json");

/// The fixtures' payments key, a test-mode Stripe-shaped key spelled in parts so no provider-shaped literal is in the
/// source; the fixtures hold [`PAYMENTS_KEY_PLACEHOLDER`] where it goes.
pub(crate) fn payments_key() -> String {
    format!("{}_{}_{}", "sk", "test", "payments_123456")
}

/// Where a feed fixture holds [`payments_key`].
pub(crate) const PAYMENTS_KEY_PLACEHOLDER: &str = "<payments-test-key>";

/// A feed fixture as the tests read it: its payments key put in.
pub(crate) fn with_payments_key(text: &str) -> String {
    text.replace(PAYMENTS_KEY_PLACEHOLDER, &payments_key())
}

fn contract_feed() -> String {
    with_payments_key(CONTRACT_FEED_TEXT)
}

fn obj(text: &str) -> Obj {
    match Json::parse(text).expect("fixture parses") {
        Json::Object(o) => o,
        _ => panic!("fixture is an object"),
    }
}

fn containers_of(json: &Json) -> Vec<Container> {
    json.as_arr()
        .expect("containers")
        .iter()
        .map(|c| {
            let c = c.as_obj().expect("container");
            Container {
                id: c.str("id").unwrap_or("").into(),
                service: c.str("service").unwrap_or("").into(),
                name: c.str("name").unwrap_or("").into(),
                state: c.str("state").unwrap_or("").into(),
                health: c.str("health").unwrap_or("").into(),
                exit_code: c.num("exitCode").unwrap_or(0.0) as i64,
                root: c.str("root").unwrap_or("").into(),
                config_hash: None,
            }
        })
        .collect()
}

fn state_dir() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("proj/.railway/local");
    std::fs::create_dir_all(&dir).unwrap();
    (tmp, dir)
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// From the contract's record and containers (only `api` chosen, api/db/cache running): the private document
// (0600) and the public one (0644) say the same states; the public one is marked redacted and names no variable,
// no warning's words and no credential in an address.
#[test]
fn the_refresher_writes_a_private_document_and_a_redacted_public_one() {
    let (_tmp, dir) = state_dir();
    std::fs::write(dir.join(PRIVATE_FILE), contract_feed()).unwrap();
    let saved: Record = serde_json::from_str(&contract_feed()).unwrap();
    let containers = containers_of(&Json::parse(CONTRACT_CONTAINERS).unwrap());
    render(
        &saved,
        &containers,
        "up",
        &dir,
        &HashMap::new(),
        &HashMap::new(),
        now_ms(),
    );
    assert_eq!(mode(&dir.join(FULL_FEED_FILE)), 0o600);
    assert_eq!(mode(&dir.join(FEED_FILE)), 0o644);
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(file)).unwrap()).unwrap()
    };
    let (full, public) = (read(FULL_FEED_FILE), read(FEED_FILE));
    let states = |doc: &serde_json::Value| -> Vec<String> {
        doc["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                format!(
                    "{} {}",
                    s["name"].as_str().unwrap(),
                    s["state"].as_str().unwrap()
                )
            })
            .collect()
    };
    let want = [
        "api healthy",
        "db healthy",
        "cache healthy",
        "web off",
        "worker off",
        "hello off",
        "heartbeat off",
    ];
    for doc in [&full, &public] {
        assert_eq!(
            (doc["overall"].as_str(), doc["phase"].as_str()),
            (Some("ready"), Some("up"))
        );
        assert_eq!(states(doc), want);
    }
    assert_eq!(public["redacted"], serde_json::json!(true));
    assert!(full.get("redacted").is_none());
    assert!(
        full["services"][1]["address"]
            .as_str()
            .unwrap()
            .contains('@')
    );
    for service in public["services"].as_array().unwrap() {
        assert!(
            !service["address"].as_str().unwrap_or("").contains('@'),
            "{service}"
        );
        for r in service["refs"].as_array().into_iter().flatten() {
            assert_eq!(
                (r["variable"].as_str(), r["output"].as_str()),
                (Some(""), Some("")),
                "{r}"
            );
        }
    }
    // No reader reads the warnings from the public document: they are not in it.
    assert!(public.get("warnings").is_none());
}

/// Lists whose members all have a `name` are matched by it; other lists member by member, as far as both go.
fn departures(fixture: &Json, written: &Json, at: &str) -> Vec<String> {
    fn kind(v: &Json) -> &'static str {
        match v {
            Json::Null => "null",
            Json::Array(_) => "array",
            Json::Object(_) => "object",
            Json::String(_) => "string",
            Json::Number(_) => "number",
            Json::Bool(_) => "boolean",
        }
    }
    if kind(fixture) != kind(written) {
        return vec![format!(
            "{at}: the fixture has {}, the engine writes {}",
            kind(fixture),
            kind(written)
        )];
    }
    match (fixture, written) {
        (Json::Array(f), Json::Array(w)) => {
            let by_name = f
                .iter()
                .all(|i| i.as_obj().and_then(|o| o.str("name")).is_some());
            f.iter()
                .enumerate()
                .flat_map(|(index, item)| {
                    if !by_name {
                        return match w.get(index) {
                            Some(ours) => departures(item, ours, &format!("{at}[{index}]")),
                            None => vec![],
                        };
                    }
                    let name = item.as_obj().and_then(|o| o.str("name")).unwrap_or("");
                    match w
                        .iter()
                        .find(|o| o.as_obj().and_then(|o| o.str("name")) == Some(name))
                    {
                        Some(ours) => departures(item, ours, &format!("{at}[{name}]")),
                        None => vec![format!(
                            "{at}[{name}]: the engine writes no member of that name"
                        )],
                    }
                })
                .collect()
        }
        (Json::Object(f), Json::Object(w)) => f
            .iter()
            .flat_map(|(k, v)| match w.get(k) {
                Some(ours) => departures(v, ours, &format!("{at}.{k}")),
                None => vec![format!("{at}.{k}: the engine writes no such field")],
            })
            .collect(),
        _ => vec![],
    }
}

#[test]
fn the_dashboards_fixture_is_a_document_the_engine_writes() {
    let (_tmp, dir) = state_dir();
    let saved: Record = serde_json::from_str(&contract_feed()).unwrap();
    let containers = containers_of(&Json::parse(CONTRACT_CONTAINERS).unwrap());
    render(
        &saved,
        &containers,
        "up",
        &dir,
        &HashMap::new(),
        &HashMap::new(),
        now_ms(),
    );
    let written = Json::parse(&std::fs::read_to_string(dir.join(FULL_FEED_FILE)).unwrap()).unwrap();
    let fixture = Json::parse(DASHBOARD).unwrap();
    let (w, f) = (written.as_obj().unwrap(), fixture.as_obj().unwrap());
    assert_eq!(
        (f.get("version"), f.get("kind")),
        (w.get("version"), w.get("kind"))
    );
    assert_eq!(departures(&fixture, &written, "$"), Vec::<String>::new());
    let names = |o: &Obj, k: &str| {
        let mut n: Vec<String> = o
            .arr(k)
            .unwrap()
            .iter()
            .map(|i| i.as_obj().unwrap().str("name").unwrap().to_string())
            .collect();
        n.sort();
        n
    };
    assert_eq!(names(f, "services"), names(w, "services"));
    assert_eq!(names(f, "buckets"), names(w, "buckets"));
    assert_eq!(f.get("slice"), w.get("slice"));
    for k in ["project", "instance", "slug", "phase", "overall"] {
        assert_eq!(f.get(k), w.get(k), "{k}");
    }
}

fn scenarios() -> Obj {
    obj(&with_payments_key(SCENARIOS_TEXT))
}

fn runtime_of(s: &Obj) -> Runtime {
    let mut rt = Runtime::default();
    let map = |k: &str| s.obj(k).cloned().unwrap_or_default();
    for (key, v) in map("builds") {
        rt.builds.insert(key, serde_json::from_value(v).unwrap());
    }
    for (key, v) in map("preDeploy") {
        rt.pre_deploy.insert(key, v.as_str().unwrap().to_string());
    }
    for (key, v) in map("lastLines") {
        rt.last_lines.insert(
            key,
            v.as_arr()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap().to_string())
                .collect(),
        );
    }
    for (key, v) in map("timings") {
        rt.timings.insert(key, serde_json::from_value(v).unwrap());
    }
    for (key, v) in map("http") {
        rt.http.insert(key, serde_json::from_value(v).unwrap());
    }
    for (key, v) in map("stages") {
        let o = v.as_obj().unwrap();
        rt.stages.insert(
            key,
            Said {
                stage: o.str("stage").unwrap().into(),
                at: o.str("at").unwrap().into(),
            },
        );
    }
    rt
}

fn secrets_of(all: &Obj) -> Vec<String> {
    all.arr("secrets")
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

fn run_scenario(all: &Obj, s: &Obj) -> Obj {
    let now = parse_date(all.str("now").unwrap()).unwrap();
    let doc = s.obj("doc").unwrap_or_else(|| all.obj("doc").unwrap());
    let facts = facts_from(all.obj("facts"));
    let containers = containers_of(s.get("containers").unwrap());
    with_runtime(
        doc,
        &facts,
        &containers,
        s.str("phase").unwrap(),
        now,
        &runtime_of(s),
    )
}

fn scenario(name: &str) -> (Obj, Obj) {
    let all = scenarios();
    let s = all
        .arr("scenarios")
        .unwrap()
        .iter()
        .find(|s| s.as_obj().unwrap().str("name") == Some(name))
        .unwrap()
        .as_obj()
        .unwrap()
        .clone();
    (all, s)
}

fn named<'a>(doc: &'a Obj, name: &str) -> &'a Obj {
    doc.arr("services")
        .unwrap()
        .iter()
        .filter_map(Json::as_obj)
        .find(|s| s.str("name") == Some(name))
        .unwrap()
}

#[test]
fn a_later_state_clears_the_detail_of_an_earlier_one() {
    let (all, bad) = scenario("unhealthy");
    let (_, up) = scenario("up");
    let was = run_scenario(&all, &bad);
    assert_eq!(
        named(&was, "web").str("detail"),
        Some("healthcheck failing")
    );
    let now = parse_date(all.str("now").unwrap()).unwrap();
    let recovered = with_runtime(
        &was,
        &facts_from(all.obj("facts")),
        &containers_of(up.get("containers").unwrap()),
        "up",
        now,
        &Runtime::default(),
    );
    assert_eq!(named(&recovered, "web").str("state"), Some("healthy"));
    assert_eq!(named(&recovered, "web").str("detail"), None);
    assert_eq!(recovered.str("overall"), Some("ready"));
    let text = serialize(&recovered, &[]);
    let parsed = obj(&text);
    assert!(!named(&parsed, "web").has("detail"));
}

#[test]
fn the_document_carries_no_secret_value() {
    let all = scenarios();
    let secrets = secrets_of(&all);
    assert!(
        secrets.contains(&payments_key()),
        "an override that the engine masks is a secret"
    );
    for s in all.arr("scenarios").unwrap() {
        let s = s.as_obj().unwrap();
        let text = serialize(&run_scenario(&all, s), &secrets);
        assert!(
            !text.contains("secret-for-"),
            "a generated secret leaked in {}",
            s.str("name").unwrap()
        );
        assert!(!text.contains(&payments_key()));
        assert!(
            !text.contains("\"env\"") && !text.contains("\"value\""),
            "variable values are not part of the document"
        );
        let db = obj(&text);
        assert!(named(&db, "db").str("address").unwrap().contains("•••"));
    }
}

#[test]
fn a_secret_equal_to_a_name_leaves_the_names() {
    let (all, s) = scenario("unhealthy");
    let mut doc = run_scenario(&all, &s);
    doc.set(
        "warnings",
        Json::parse(r#"[{"subject":"api","message":"PAYMENTS_API_KEY is sampleapp here"}]"#)
            .unwrap(),
    );
    let secrets: Vec<String> = ["sampleapp", "worker", "production", "healthy"]
        .map(String::from)
        .to_vec();
    let parsed = obj(&serialize(&doc, &secrets));
    assert_eq!(parsed.str("project"), Some("sampleapp"));
    assert_eq!(parsed.str("slug"), doc.str("slug"));
    assert_eq!(parsed.str("canvasUrl"), doc.str("canvasUrl"));
    for k in [
        "name",
        "key",
        "state",
        "publicUrl",
        "privateDomain",
        "source",
        "dependsOn",
        "refs",
        "volumes",
    ] {
        for (a, b) in parsed
            .arr("services")
            .unwrap()
            .iter()
            .zip(doc.arr("services").unwrap())
        {
            assert_eq!(
                a.as_obj().unwrap().get(k),
                b.as_obj().unwrap().get(k),
                "{k}"
            );
        }
    }
    assert_eq!(named(&parsed, "worker").str("name"), Some("worker"));
    assert_eq!(named(&parsed, "web").str("state"), Some("unhealthy"));
    assert_eq!(
        parsed.arr("warnings").unwrap()[0]
            .as_obj()
            .unwrap()
            .str("message"),
        Some("PAYMENTS_API_KEY is ••• here")
    );
}

#[test]
fn blanking_covers_every_free_text_position() {
    let (all, s) = scenario("failed");
    let secret = "p\"a\\ss word";
    let mut doc = run_scenario(&all, &s);
    let services: Vec<Json> = doc
        .arr("services")
        .unwrap()
        .iter()
        .map(|sv| {
            let o = sv.as_obj().unwrap();
            if o.str("name") != Some("api") {
                return sv.clone();
            }
            Json::Object(
                o.clone()
                    .with("detail", format!("exited: {secret}"))
                    .with(
                        "build",
                        Obj::new()
                            .with("state", "failed")
                            .with("stage", format!("echo {secret}"))
                            .with("error", format!("bad {secret}")),
                    )
                    .with("address", format!("postgres://u:{secret}@host/db"))
                    .with("somethingNew", secret),
            )
        })
        .collect();
    doc.set("services", services);
    doc.set(
        "checks",
        Obj::new()
            .with("at", "x")
            .with("passed", 0.0)
            .with("failed", 1.0)
            .with(
                "results",
                vec![Json::Object(
                    Obj::new()
                        .with("group", "Reference")
                        .with("ok", false)
                        .with("subject", "api")
                        .with("what", format!("X={secret}"))
                        .with("target", format!("u:{secret}@db:5432"))
                        .with("detail", secret)
                        .with("to", Json::Array(vec![])),
                )],
            ),
    );
    doc.set(
        "warnings",
        vec![Json::Object(
            Obj::new().with("subject", "api").with("message", secret),
        )],
    );
    doc.set(
        "laterField",
        Obj::new().with("nested", vec![secret.to_string()]),
    );
    let text = serialize(&doc, &[secret.to_string()]);
    assert!(!text.contains(secret) && !text.contains("p\\\"a\\\\ss word"));
    let parsed = obj(&text);
    let api = named(&parsed, "api");
    let build = api.obj("build").unwrap();
    assert_eq!(
        [
            api.str("detail"),
            build.str("stage"),
            build.str("error"),
            api.str("address"),
            api.str("somethingNew")
        ],
        [
            Some("exited: •••"),
            Some("echo •••"),
            Some("bad •••"),
            Some("postgres://u:•••@host/db"),
            Some("•••")
        ]
    );
    assert_eq!(
        Json::Object(
            parsed.obj("checks").unwrap().arr("results").unwrap()[0]
                .as_obj()
                .unwrap()
                .clone()
        ),
        Json::parse(
            r#"{"group":"Reference","ok":false,"subject":"api","what":"X=•••","target":"u:•••@db:5432","detail":"•••","to":[]}"#
        )
        .unwrap()
    );
    assert_eq!(
        Json::Object(parsed.obj("laterField").unwrap().clone()).stringify(),
        r#"{"nested":["•••"]}"#
    );
}

#[test]
fn nothing_but_status_is_public() {
    let (all, s) = scenario("crashed");
    let out = run_scenario(&all, &s);
    let public = public_feed(&out);
    assert_eq!(public.get("redacted"), Some(&Json::Bool(true)));
    for sv in public.arr("services").unwrap() {
        let sv = sv.as_obj().unwrap();
        assert!(!sv.has("lastLines"));
        if let Some(b) = sv.obj("build") {
            assert_eq!(b.len(), 1);
        }
        for r in sv.arr("refs").unwrap() {
            let r = r.as_obj().unwrap();
            assert_eq!((r.str("variable"), r.str("output")), (Some(""), Some("")));
        }
        if let Some(a) = sv.str("address") {
            assert!(!a.contains('@'), "{a}");
        }
    }
    assert!(named(&out, "worker").has("lastLines"));
}

#[test]
fn related_machines_are_listed_as_the_clone_jobs_handed_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("sampleapp");
    // Beside the project is never read: only the state directory's record.
    std::fs::write(
        tmp.path().join(RELATED_FILE),
        r#"{"kind":"railway.related","rows":[]}"#,
    )
    .unwrap();
    assert_eq!(related_of(&root), None);
    let file = crate::commands::stack_engine::base::paths::state_dir(&root).join(RELATED_FILE);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let at = "2026-12-07T18:20:00.000Z";
    let rows = format!(
        r#"[{{"label":"a","id":"id-a","state":"ready","parentLabel":"base","at":"{at}"}},{{"label":"a2","id":"id-a2","state":"refused","error":"the base was written to while its disk was copied; this clone was destroyed, not handed over","parentLabel":"a","at":"{at}"}},{{"label":"d","state":"cloning","at":"{at}"}},{{"label":"bad","state":"exploded","parentLabel":"base","at":"{at}"}},{{"label":"","state":"ready","parentLabel":"base","at":"{at}"}},{{"label":"undated","state":"ready","parentLabel":"base","at":"soon"}}]"#
    );
    std::fs::write(
        &file,
        format!(r#"{{"kind":"railway.related","rows":{rows}}}"#),
    )
    .unwrap();
    let got = Json::Array(related_of(&root).unwrap());
    assert_eq!(
        got,
        Json::parse(&format!(
            r#"[{{"label":"a","id":"id-a","state":"ready","parentLabel":"base","at":"{at}"}},{{"label":"a2","id":"id-a2","state":"refused","error":"the base was written to while its disk was copied; this clone was destroyed, not handed over","parentLabel":"a","at":"{at}"}},{{"label":"d","state":"cloning","parentLabel":"base","at":"{at}"}}]"#
        ))
        .unwrap()
    );
    std::fs::write(&file, r#"{"kind":"something.else","rows":[]}"#).unwrap();
    assert_eq!(related_of(&root), None);
    std::fs::write(&file, "not json").unwrap();
    assert_eq!(related_of(&root), None);
    std::fs::write(&file, r#"{"kind":"railway.related","rows":[{"label":"a","state":"ready","url":"https://web-a.example.app","at":"2026-12-08T22:00:00.000Z"},{"label":"b","state":"ready","url":"javascript:alert(1)","at":"2026-12-08T22:00:00.000Z"},{"label":"c","state":"ready","url":"https://web-c.example.app/path?x=1","at":"2026-12-08T22:00:00.000Z"},{"label":"d","state":"ready","url":7,"at":"2026-12-08T22:00:00.000Z"}]}"#).unwrap();
    let urls: Vec<Option<String>> = related_of(&root)
        .unwrap()
        .iter()
        .map(|r| r.as_obj().unwrap().str("url").map(str::to_string))
        .collect();
    assert_eq!(
        urls,
        vec![
            Some("https://web-a.example.app".to_string()),
            None,
            None,
            None
        ]
    );
    // A clone's own document never lists them.
    let doc = obj(r#"{"slug":"x","clone":{"label":"f"},"related":[{"label":"old"}]}"#);
    std::fs::write(
        &file,
        format!(r#"{{"kind":"railway.related","rows":{rows}}}"#),
    )
    .unwrap();
    assert_eq!(
        Json::Object(with_related(&doc, &root)),
        Json::parse(r#"{"slug":"x","clone":{"label":"f"}}"#).unwrap()
    );
}

#[test]
fn the_filesystem_a_path_lives_on() {
    let mountinfo = [
        "25 1 254:0 / / rw,relatime - ext4 /dev/vda rw",
        "30 25 0:22 / /proc rw - proc proc rw",
        "41 25 254:32 / /data/db rw,relatime - ext4 /dev/vdc rw",
        "42 25 254:48 / /data/my\\040cache rw - xfs /dev/vdd rw",
        "50 25 0:40 / /var/lib/docker/overlay2/x/merged rw - overlay overlay rw",
    ]
    .join("\n");
    let p = |s: &str| mount_point_of(&mountinfo, s);
    assert_eq!(p("/data/db"), Some(("/data/db".into(), "ext4".into())));
    assert_eq!(
        p("/data/db/pgdata"),
        Some(("/data/db".into(), "ext4".into()))
    );
    assert_eq!(
        p("/data/my cache/x"),
        Some(("/data/my cache".into(), "xfs".into()))
    );
    assert_eq!(p("/data/dbx"), None);
    assert_eq!(p("/srv/postgres"), None);
    assert_eq!(p("/var/lib/docker/overlay2/x/merged/a"), None);
    let inspected = r#"db|/sampleapp-db-1|[{"Type":"bind","Source":"/data/db","Destination":"/var/lib/postgresql/data"},{"Type":"bind","Source":"/var/run/docker.sock","Destination":"/var/run/docker.sock"}]
cache|/sampleapp-cache-1|[{"Type":"volume","Name":"sampleapp_cache-data","Source":"/var/lib/docker/volumes/x/_data","Destination":"/bitnami"}]"#;
    let mounts = mounts_of(inspected, p, "/work/sampleapp/.railway/local");
    assert_eq!(
        serde_json::to_string(&mounts).unwrap(),
        r#"[{"service":"cache","container":"sampleapp-cache-1","mountPath":"/bitnami","kind":"volume","source":"sampleapp_cache-data"},{"service":"db","container":"sampleapp-db-1","mountPath":"/var/lib/postgresql/data","kind":"clone","source":"/data/db","machineMountPath":"/data/db","filesystem":"ext4"}]"#
    );
}

#[test]
fn the_changes_document_is_summarised_in_public() {
    let (_tmp, dir) = state_dir();
    let full = r#"{"version":1,"kind":"railway.changes","generatedAt":"2026-12-04T20:00:00.000Z","available":true,"root":"sampleapp","base":{"ref":"seed","commit":"abc","subject":"secret subject","branch":"main"},"files":[{"path":"apps/api/x.ts","status":"modified","additions":1,"deletions":0,"binary":false,"services":["api"],"patch":"diff"}],"totalFiles":1,"capped":false,"additions":1,"deletions":0,"services":[{"name":"api","files":1,"additions":1,"deletions":0}],"config":false}"#;
    write_atomic_if_changed(&dir.join(FULL_CHANGES_FILE), format!("{full}\n"), 0o600).unwrap();
    write_changes(&dir);
    assert_eq!(
        std::fs::read_to_string(dir.join(CHANGES_FILE)).unwrap(),
        "{\"version\":1,\"kind\":\"railway.changes\",\"generatedAt\":\"2026-12-04T20:00:00.000Z\",\"available\":true,\"root\":\"sampleapp\",\"base\":{\"ref\":\"seed\",\"commit\":\"abc\",\"subject\":\"\",\"branch\":\"main\"},\"files\":[],\"totalFiles\":1,\"capped\":false,\"additions\":1,\"deletions\":0,\"services\":[{\"name\":\"api\",\"files\":1,\"additions\":1,\"deletions\":0}],\"config\":false,\"redacted\":true}\n"
    );
    assert_eq!(mode(&dir.join(CHANGES_FILE)), 0o644);
    assert_eq!(
        Json::Object(changes_summary(&dir).unwrap()),
        Json::parse(
            r#"{"updatedAt":"2026-12-04T20:00:00.000Z","available":true,"files":1,"additions":1,"deletions":0,"services":["api"]}"#
        )
        .unwrap()
    );
    // A document an older writer left in the site with its diffs is moved out of it.
    std::fs::remove_file(dir.join(FULL_CHANGES_FILE)).unwrap();
    std::fs::write(dir.join(CHANGES_FILE), full).unwrap();
    write_changes(&dir);
    assert!(
        std::fs::read_to_string(dir.join(FULL_CHANGES_FILE))
            .unwrap()
            .contains("\"patch\":\"diff\"")
    );
    assert!(
        !std::fs::read_to_string(dir.join(CHANGES_FILE))
            .unwrap()
            .contains("patch")
    );
}

/// A Docker that says what it is told to.
struct FakeDocker {
    rows: std::sync::Mutex<Vec<Container>>,
}

impl Docker for FakeDocker {
    fn ps<'a>(&'a self, _project: &'a str) -> BoxFut<'a, Option<Vec<Container>>> {
        let rows = Some(self.rows.lock().unwrap().clone());
        Box::pin(async move { rows })
    }
    fn logs_of_this_run<'a>(&'a self, _name: &'a str, _lines: usize) -> BoxFut<'a, String> {
        Box::pin(async { String::new() })
    }
    fn events(&self, _project: &str) -> Option<mpsc::UnboundedReceiver<ContainerEvent>> {
        None
    }
    fn mounts<'a>(&'a self, _project: &'a str, _state_dir: &'a str) -> BoxFut<'a, Option<Mounts>> {
        Box::pin(async { None })
    }
}

async fn wait_for(what: impl Fn() -> bool, ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if what() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    what()
}

// The refresher writes the document, and leaves when another refresher takes the stack over.
#[tokio::test]
async fn the_refresher_task_renders_and_yields_to_another() {
    let (_tmp, dir) = state_dir();
    // Without its routes: the refresher would ask the route's (public) host for its front page.
    let mut record = obj(&contract_feed());
    record.remove("routes");
    let record = format!("{}\n", Json::Object(record).stringify());
    std::fs::write(dir.join(PRIVATE_FILE), &record).unwrap();
    let containers = containers_of(&Json::parse(CONTRACT_CONTAINERS).unwrap());
    let docker = Arc::new(FakeDocker {
        rows: std::sync::Mutex::new(containers),
    });
    let stop = CancellationToken::new();
    let refresher = Refresher {
        state_dir: dir.clone(),
        slug: "sampleapp-sidecar".into(),
        docker: docker.clone(),
        guard: None,
    };
    let task = refresher.spawn(stop.clone());
    let full = dir.join(FULL_FEED_FILE);
    assert!(wait_for(|| full.exists(), 8000).await, "the first document");
    let pid = std::fs::read_to_string(dir.join(PID_FILE)).unwrap();
    assert!(pid.starts_with(&format!("{}\n", std::process::id())));
    assert_eq!(
        obj(&std::fs::read_to_string(&full).unwrap()).str("overall"),
        Some("ready")
    );

    // Another refresher takes over: this one goes.
    std::fs::write(dir.join(PID_FILE), "1\nsomeone-else\n").unwrap();
    std::fs::write(dir.join(PRIVATE_FILE), &record).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(8), task).await;
    assert!(ended.is_ok(), "the refresher left when another took over");
    stop.cancel();
}

// A service of the live stack that goes bad after it was live (here: running, failing its healthcheck) is published in
// `S/unhealthy.json` (what /state.unhealthy says) with since when, why, the live generation and its lines, by its name;
// cleared once it is well again.
#[tokio::test]
async fn a_service_gone_bad_after_it_was_live_is_said_and_cleared_when_well() {
    let (_tmp, dir) = state_dir();
    let mut record = obj(&contract_feed());
    record.remove("routes");
    let record = format!("{}\n", Json::Object(record).stringify());
    std::fs::write(dir.join(PRIVATE_FILE), &record).unwrap();
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    std::fs::write(dir.join("workspace/applied.json"), r#"{"applied":3}"#).unwrap();
    let mut rows = containers_of(&Json::parse(CONTRACT_CONTAINERS).unwrap());
    let web = rows
        .iter()
        .position(|c| !c.service.is_empty() && c.service != ROUTER_KEY && c.state == "running")
        .expect("a running service");
    let key = rows[web].service.clone();
    let docker = Arc::new(FakeDocker {
        rows: std::sync::Mutex::new(rows.clone()),
    });
    let stop = CancellationToken::new();
    let task = Refresher {
        state_dir: dir.clone(),
        slug: "sampleapp-sidecar".into(),
        docker: docker.clone(),
        guard: None,
    }
    .spawn(stop.clone());
    let file = dir.join(UNHEALTHY_FILE);
    assert!(wait_for(|| dir.join(FULL_FEED_FILE).exists(), 8000).await);
    assert!(!file.exists(), "nothing is bad yet");
    // It goes bad.
    rows[web].health = "unhealthy".into();
    *docker.rows.lock().unwrap() = rows.clone();
    std::fs::write(dir.join(PRIVATE_FILE), &record).unwrap();
    assert!(wait_for(|| file.exists(), 10_000).await, "said");
    let said: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let (name, row) = said.as_object().unwrap().iter().next().unwrap();
    assert!(!name.is_empty());
    assert_eq!(
        (
            row["why"].clone(),
            row["generation"].clone(),
            row["since"].is_string(),
            row["lines"].is_array()
        ),
        (
            serde_json::json!("fails its healthcheck"),
            serde_json::json!(3),
            true,
            true
        ),
        "{said} (key {key})"
    );
    // Well again: cleared.
    rows[web].health = "healthy".into();
    *docker.rows.lock().unwrap() = rows;
    std::fs::write(dir.join(PRIVATE_FILE), &record).unwrap();
    assert!(wait_for(|| !file.exists(), 10_000).await, "cleared");
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(8), task).await;
}

#[test]
fn the_state_feeds_changes_block_carries_the_work_counts_and_no_path() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    std::fs::create_dir_all(state.join("router/full")).unwrap();
    let doc = r#"{"version":1,"kind":"railway.changes","generatedAt":"2026-12-11T06:00:00.000Z","available":true,"root":"app","totalFiles":3,"additions":4,"deletions":1,"services":[{"name":"api","files":3,"additions":4,"deletions":1}],"config":false,"work":{"head":"bbbb","start":{"commit":"aaaa","from":"branch"},"ahead":1,"committedFiles":["apps/api/a.ts","apps/api/b.ts"],"committedFileCount":2,"uncommittedFiles":["apps/api/c.ts"],"uncommittedFileCount":1}}"#;
    std::fs::write(state.join(FULL_CHANGES_FILE), doc).unwrap();
    let block = changes_summary(state).unwrap();
    let keys: BTreeSet<&str> = block.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "updatedAt",
            "available",
            "files",
            "additions",
            "deletions",
            "services",
            "work"
        ])
    );
    let work = block.obj("work").unwrap();
    assert_eq!(work.num("ahead"), Some(1.0));
    assert_eq!(work.num("committedFileCount"), Some(2.0));
    assert_eq!(work.num("uncommittedFileCount"), Some(1.0));
    assert_eq!(work.obj("start").unwrap().str("from"), Some("branch"));
    assert!(work.get("committedFiles").is_none() && work.get("uncommittedFiles").is_none());
    assert!(work.get("upstream").is_none() && work.get("pushed").is_none());
    let served = public_changes(&read_json::<Obj>(&state.join(FULL_CHANGES_FILE)).unwrap());
    assert_eq!(served.obj("work"), Some(work));
    std::fs::write(
        state.join(FULL_CHANGES_FILE),
        doc.split(r#","work""#).next().unwrap().to_string() + "}",
    )
    .unwrap();
    assert!(changes_summary(state).unwrap().get("work").is_none());
}

// after a sync saw web answer, Docker's healthcheck (lagging by its interval) is not taken as web
// being bad; a real exit, a restart loop, or the standing check's own refusal still is, at once.
#[test]
fn only_a_lagging_healthcheck_is_outweighed_by_a_syncs_answer() {
    use std::collections::BTreeMap;
    let mut bad: BTreeMap<String, (String, String)> = BTreeMap::new();
    bad.insert(
        "web".into(),
        ("fails its healthcheck".into(), "p-web-1".into()),
    );
    bad.insert("api".into(), ("exited 1".into(), "p-api-1".into()));
    bad.insert("worker".into(), ("restarting".into(), "p-worker-1".into()));
    bad.insert(
        "queue".into(),
        ("fails its healthcheck".into(), "p-queue-1".into()),
    );
    let confirmed = |_: &str| Some(1_000);
    let none: BTreeMap<String, ()> = BTreeMap::new();
    assert_eq!(
        healthcheck_lag_only(&bad, &none, confirmed, 5_000),
        ["queue", "web"]
    );
    // The standing check finds web not answering: said bad, whatever the sync saw.
    let mut refusing: BTreeMap<String, ()> = BTreeMap::new();
    refusing.insert("web".into(), ());
    assert_eq!(
        healthcheck_lag_only(&bad, &refusing, confirmed, 5_000),
        ["queue"]
    );
    // Past the bound: Docker's word again.
    assert!(healthcheck_lag_only(&bad, &none, confirmed, 1_000 + CONFIRMED_TRUSTED_MS).is_empty());
    // Never confirmed: nothing outweighed.
    assert!(healthcheck_lag_only(&bad, &none, |_| None, 5_000).is_empty());
}

// A dev server's failure whose stage goes on with a character of more than one byte right after its prefix is said,
// not a crash of the engine.
#[test]
fn a_dev_failure_stage_with_a_wide_character_after_its_prefix_is_said() {
    let service = obj(r#"{"name":"web","key":"web","replicas":{"wanted":1}}"#);
    let running = Container {
        service: "web".into(),
        state: "running".into(),
        health: "healthy".into(),
        ..Default::default()
    };
    let stage = format!("{DEV_FAILED}é boom");
    let state = service_state(&service, None, &[&running], "up", None, Some(&stage));
    assert_eq!(state.str("state"), Some("crashed"));
    assert_eq!(
        state.str("detail"),
        Some("its dev server failed on the last edit:  boom")
    );
}

// A value that looks like a secret in each free-text field of the full document (a start's reason, a clone's error,
// an outage's why, a service's source line, its lines, a warning, the guard's detail, a field added later) is in no
// part of the public document: dropped where no reader reads it, blanked where one shows it.
#[test]
fn the_public_document_carries_no_secret_from_any_free_text_field() {
    let (all, s) = scenario("crashed");
    let mut doc = run_scenario(&all, &s);
    // A live Stripe-shaped key, spelled in parts so the source holds no provider-shaped literal.
    let secret = format!("{}_{}_{}", "sk", "live", "9f8e7d6c5b4a");
    let secret = secret.as_str();
    let services: Vec<Json> = doc
        .arr("services")
        .unwrap()
        .iter()
        .map(|sv| {
            Json::Object(
                sv.as_obj()
                    .unwrap()
                    .clone()
                    .with("source", format!("npm start --key {secret}"))
                    .with("lastLines", vec![format!("using {secret}")])
                    .with("somethingNew", secret),
            )
        })
        .collect();
    doc.set("services", services);
    doc.set(
        "start",
        Obj::new()
            .with("how", "cold")
            .with("reason", format!("asked with {secret}")),
    );
    doc.set(
        "related",
        vec![Json::Object(
            Obj::new()
                .with("label", "a")
                .with("state", "refused")
                .with("error", format!("the copy failed: {secret}"))
                .with("parentLabel", "base")
                .with("at", "2026-12-12T00:00:00.000Z"),
        )],
    );
    doc.set(
        "unhealthy",
        Obj::new().with(
            "web",
            Obj::new()
                .with("since", "2026-12-12T00:00:00.000Z")
                .with("why", format!("exited: {secret}"))
                .with("lines", vec![secret.to_string()]),
        ),
    );
    doc.set(
        "warnings",
        vec![Json::Object(
            Obj::new().with("subject", "api").with("message", secret),
        )],
    );
    doc.set(
        "machine",
        Obj::new()
            .with("mounts", Obj::new().with("readAt", "t"))
            .with(
                "guard",
                Obj::new()
                    .with("readAt", "t")
                    .with("state", "s")
                    .with("detail", secret),
            ),
    );
    doc.set("unread", Obj::new().with("why", secret));
    doc.set("laterField", secret);
    let text = serialize_public(&doc, &[secret.to_string()]);
    assert!(!text.contains(secret), "{text}");
    let public = obj(&text);
    for gone in ["start", "warnings", "machine", "unread", "laterField"] {
        assert!(public.get(gone).is_none(), "{gone}");
    }
    let web = named(&public, "web");
    assert_eq!(web.str("source"), Some("npm start --key •••"));
    assert!(!web.has("lastLines") && !web.has("somethingNew"));
}

// Every field a reader of the public document reads (the server's machine tools, the MCP app, the dashboard
// without a token) is in it, with the same name and shape.
#[test]
fn the_public_document_keeps_every_field_its_readers_read() {
    let full = Json::parse(
        r#"{"version":1,"kind":"railway.state","updatedAt":"t","project":"p","instance":"i","slug":"s",
        "environment":"e","phase":"up","overall":"ready","upStartedAt":"t",
        "slice":{"running":1,"total":2,"off":["x"],"only":["web"]},
        "services":[{"name":"web","key":"web","kind":"service","engine":"node","source":"apps/web","mode":"dev",
          "image":"i","cron":"* * * * *","state":"crashed","detail":"exited 1",
          "build":{"state":"failed","error":"e","stage":"s","step":1},
          "timing":{"build":{"startedAt":"a","finishedAt":"b"},"deploy":{"startedAt":"a","finishedAt":"b"},
            "preDeploy":{"startedAt":"a","finishedAt":"b"},"start":{"startedAt":"a","finishedAt":"b"}},
          "replicas":{"wanted":1,"declared":1,"running":0,"healthy":0},"publicUrl":"https://w",
          "http":{"state":"answered","at":"t","status":200,"ms":3,"error":"x","frameable":true,"frameBlockedBy":"x",
            "frameAncestors":["x"],"xFrameOptions":"x","frameRewritten":true,"frameAncestorsOriginal":["x"],
            "xFrameOptionsOriginal":"x","frameBusting":true},
          "healthcheck":"/h","privateDomain":"web.railway.internal","address":"http://web:3000",
          "dependsOn":["db"],"refs":[{"variable":"V","target":"db","output":"O"}],
          "volumes":[{"name":"v","mountPath":"/m","source":"s","own":true,"hostPath":"/h","machineMountPath":"/d",
            "filesystem":"ext4","usedBytes":1,"sizeBytes":2}]}],
        "buckets":[{"name":"b","bucket":"bb","state":"healthy"}],
        "checks":{"at":"t","passed":1,"failed":0,"results":[{"group":"g","ok":true,"subject":"s","what":"w",
          "target":"t","detail":"d","to":["db"]}]},
        "changes":{"updatedAt":"t","available":true,"files":1,"additions":1,"deletions":0,"services":["web"],
          "work":{"head":"h","start":{"commit":"c","from":"seed"},"ahead":1,"committedFileCount":1,
            "uncommittedFileCount":0,"upstream":"u","pushed":true}},
        "related":[{"label":"a","id":"i","state":"ready","error":"e","url":"https://a","parentLabel":"base","at":"t"}],
        "clone":{"label":"f","parent":"p","parentLabel":"pl","base":"b","depth":1},
        "template":{"name":"n","savedAt":"t","from":"f","volumes":[{"service":"db","mountPath":"/m",
          "sourceVolumeInstanceId":"v"}]},
        "unhealthy":{"web":{"since":"t","why":"w"}},
        "recovered":{"web":{"since":"t","until":"u","ms":1,"why":"w"}},
        "paused":{"web":{"since":"t","until":"u","ms":1,"why":"w"}}}"#,
    )
    .unwrap();
    let public = Json::Object(public_feed(full.as_obj().unwrap()));
    let read = [
        "kind",
        "version",
        "redacted",
        "updatedAt",
        "project",
        "slug",
        "instance",
        "environment",
        "phase",
        "overall",
        "upStartedAt",
        "slice.only",
        "slice.off",
        "slice.running",
        "slice.total",
        "services.0.name",
        "services.0.key",
        "services.0.kind",
        "services.0.engine",
        "services.0.source",
        "services.0.mode",
        "services.0.image",
        "services.0.cron",
        "services.0.state",
        "services.0.detail",
        "services.0.build.state",
        "services.0.timing.build.startedAt",
        "services.0.timing.deploy.finishedAt",
        "services.0.timing.preDeploy.finishedAt",
        "services.0.timing.start.finishedAt",
        "services.0.replicas.wanted",
        "services.0.replicas.healthy",
        "services.0.replicas.declared",
        "services.0.replicas.running",
        "services.0.publicUrl",
        "services.0.http.state",
        "services.0.http.at",
        "services.0.http.status",
        "services.0.http.ms",
        "services.0.http.error",
        "services.0.http.frameable",
        "services.0.http.frameBlockedBy",
        "services.0.http.frameAncestors",
        "services.0.http.xFrameOptions",
        "services.0.http.frameRewritten",
        "services.0.http.frameAncestorsOriginal",
        "services.0.http.xFrameOptionsOriginal",
        "services.0.http.frameBusting",
        "services.0.healthcheck",
        "services.0.privateDomain",
        "services.0.address",
        "services.0.dependsOn",
        "services.0.refs.0.variable",
        "services.0.refs.0.target",
        "services.0.refs.0.output",
        "services.0.volumes.0.name",
        "services.0.volumes.0.mountPath",
        "services.0.volumes.0.source",
        "services.0.volumes.0.hostPath",
        "services.0.volumes.0.machineMountPath",
        "services.0.volumes.0.own",
        "services.0.volumes.0.usedBytes",
        "services.0.volumes.0.sizeBytes",
        "services.0.volumes.0.filesystem",
        "buckets.0.name",
        "buckets.0.state",
        "buckets.0.bucket",
        "checks.passed",
        "checks.failed",
        "checks.at",
        "checks.results.0.group",
        "checks.results.0.ok",
        "checks.results.0.subject",
        "checks.results.0.what",
        "checks.results.0.target",
        "checks.results.0.detail",
        "checks.results.0.to",
        "changes.updatedAt",
        "changes.available",
        "changes.files",
        "changes.additions",
        "changes.deletions",
        "changes.services",
        "changes.work.head",
        "changes.work.start.commit",
        "changes.work.start.from",
        "changes.work.ahead",
        "changes.work.committedFileCount",
        "changes.work.uncommittedFileCount",
        "changes.work.upstream",
        "changes.work.pushed",
        "related.0.label",
        "related.0.state",
        "related.0.id",
        "related.0.error",
        "related.0.url",
        "related.0.parentLabel",
        "related.0.at",
        "clone.label",
        "clone.parent",
        "clone.base",
        "clone.parentLabel",
        "clone.depth",
        "template.name",
        "template.savedAt",
        "template.from",
        "template.volumes.0.service",
        "template.volumes.0.mountPath",
        "template.volumes.0.sourceVolumeInstanceId",
        "unhealthy.web.why",
        "unhealthy.web.since",
        "recovered.web.until",
        "recovered.web.ms",
        "recovered.web.since",
        "recovered.web.why",
        "paused.web.until",
        "paused.web.why",
    ];
    let at = |path: &str| {
        path.split('.')
            .try_fold(&public, |v, step| match step.parse::<usize>() {
                Ok(i) => v.as_arr()?.get(i),
                Err(_) => v.as_obj()?.get(step),
            })
    };
    let missing: Vec<&str> = read.iter().copied().filter(|p| at(p).is_none()).collect();
    assert!(missing.is_empty(), "{missing:?}");
}

// A value nobody declared secret, in each shape a free-text field of the public document may carry it.
#[test]
fn free_text_in_the_public_document_masks_a_plain_credential() {
    let plain = "plainvalue42";
    for text in [
        format!("connect postgres://app:{plain}@db:5432/x refused"),
        format!("exited: API_TOKEN={plain} was rejected"),
        format!("node server.js --password {plain}"),
        format!("header Authorization: Bearer {plain}"),
        format!("db_password: \"{plain}\""),
    ] {
        let masked = mask_free_text(&text);
        assert!(!masked.contains(plain), "{masked}");
    }
    assert_eq!(
        mask_free_text("exited 1: connection refused"),
        "exited 1: connection refused"
    );
}

// "a quiet stack leaves its files alone": a render that changes only `updatedAt` writes nothing; any other change
// is written.
#[test]
fn a_feed_document_is_written_only_when_it_says_something_new() {
    let was =
        r#"{"kind":"feed","updatedAt":"2026-01-01T00:00:00.000Z","phase":"ready","services":[]}"#;
    let later =
        r#"{"kind":"feed","updatedAt":"2026-01-01T00:00:09.000Z","phase":"ready","services":[]}"#;
    let moved = r#"{"kind":"feed","updatedAt":"2026-01-01T00:00:09.000Z","phase":"starting","services":[]}"#;
    assert!(same_but_updated_at(Some(was), later));
    assert!(!same_but_updated_at(Some(was), moved));
    assert!(!same_but_updated_at(None, later), "no file yet: written");
    assert!(!same_but_updated_at(Some("not json"), later));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    write_feed_doc(&path, was.to_string(), 0o600);
    let first = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_feed_doc(&path, later.to_string(), 0o600);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), was);
    write_feed_doc(&path, moved.to_string(), 0o600);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), moved);
}

// "a front page asked again that answers the same, only later or faster, is not news"
#[test]
fn front_page_answers_are_the_same_whatever_their_times() {
    let page = |state: &str, ms: u64, at: &str| FrontPage {
        state: state.into(),
        status: Some(200),
        ms: Some(ms),
        at: Some(at.into()),
        ..Default::default()
    };
    let known: BTreeMap<String, FrontPage> = [("web".to_string(), page("ok", 40, "a"))].into();
    let again: BTreeMap<String, FrontPage> = [("web".to_string(), page("ok", 900, "b"))].into();
    let down: BTreeMap<String, FrontPage> = [("web".to_string(), page("error", 900, "b"))].into();
    assert!(same_answers(&known, &again));
    assert!(!same_answers(&known, &down));
    assert!(!same_answers(&known, &BTreeMap::new()));
}

// "the front pages are asked when what answers may have changed, never on a timer alone"
#[test]
fn front_pages_are_asked_on_a_change_not_on_a_timer() {
    // In step with the router, nothing moved, every answer known: not asked.
    assert_eq!(
        probe_turn(None, None, None, 0, false, false),
        (false, false)
    );
    // A container of a route moved, or an answer is not known: asked.
    assert_eq!(probe_turn(None, None, None, 0, true, false), (true, false));
    assert_eq!(probe_turn(None, None, None, 0, false, true), (true, false));
    // A new router file: asked once the router serves it.
    assert_eq!(
        probe_turn(Some("f2"), Some("f2"), Some("f1"), 0, false, false),
        (true, false)
    );
    assert_eq!(
        probe_turn(Some("f2"), Some("f1"), Some("f1"), 0, false, false),
        (false, true)
    );
}
