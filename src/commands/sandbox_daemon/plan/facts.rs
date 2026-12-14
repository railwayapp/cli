//! What a plan says a person gets, as short lines a test can compare: each service with its source, port,
//! replicas, restart, public address, start order and volumes; each variable the planner resolved or could not
//! (not the platform's own); the router's routes; what is off, blocked, attached, not emulated or warned of
//! (by subject, not wording). Plans are compared by these facts, never byte for byte.

use serde_json::Value;

fn list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => "-".into(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The facts of a plan (a `LocalPlan` as JSON), in plan order.
pub fn of(plan: &Value) -> Vec<String> {
    let mut facts = Vec::new();
    for s in plan["services"].as_array().into_iter().flatten() {
        let name = text(&s["name"]);
        let source = match &s["build"] {
            Value::Object(build) => format!(
                "build {} start={}",
                text(&build["context"]),
                text(build.get("startCommand").unwrap_or(&s["start"]))
            ),
            _ => format!("image {}", text(&s["image"])),
        };
        let volumes: Vec<String> = s["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| format!("{}:{}", text(&v["volume"]), text(&v["mountPath"])))
            .collect();
        facts.push(format!(
            "service {name}: {} {source} port={} replicas={}/{} restart={} public={} depends=[{}] volumes=[{}] pre={} cron={}",
            text(&s["kind"]),
            text(&s["port"]),
            text(&s["replicas"]),
            text(&s["declaredReplicas"]),
            text(&s["restart"]),
            text(s.get("publicUrl").unwrap_or(&Value::Null)),
            list(&s["dependsOn"]).join(","),
            volumes.join(","),
            list(&s["preDeploy"]).len(),
            text(s.get("cron").unwrap_or(&Value::Null)),
        ));
        let mut own: Vec<&str> = Vec::new();
        for (key, entry) in s["env"].as_object().into_iter().flatten() {
            match entry["origin"].as_str() {
                Some("railway") => {}
                Some("database") => own.push(key),
                origin => facts.push(format!(
                    "env {name} {key}={} ({}{})",
                    text(&entry["value"]),
                    origin.unwrap_or("-"),
                    entry["detail"]
                        .as_str()
                        .map(|d| format!(" {d}"))
                        .unwrap_or_default()
                )),
            }
        }
        if !own.is_empty() {
            facts.push(format!("env {name} database: {}", own.join(",")));
        }
    }
    let router = &plan["router"];
    facts.push(format!("router {}", text(&router["port"])));
    for r in router["routes"].as_array().into_iter().flatten() {
        facts.push(format!(
            "route {} -> {}:{} listen={} external={}",
            text(&r["host"]),
            text(&r["upstream"]),
            text(&r["port"]),
            text(&r["listen"]),
            text(&r["external"])
        ));
    }
    for (field, label) in [("volumes", "volume"), ("off", "off"), ("buckets", "bucket")] {
        for item in plan[field].as_array().into_iter().flatten() {
            facts.push(format!(
                "{label} {}",
                item.get("name").map(text).unwrap_or_else(|| text(item))
            ));
        }
    }
    for (field, label) in [
        ("attached", "attached"),
        ("notEmulated", "not emulated"),
        ("warnings", "warning"),
        ("blocked", "blocked"),
    ] {
        for item in plan[field].as_array().into_iter().flatten() {
            let subject = ["subject", "name"]
                .iter()
                .find_map(|k| item.get(*k).and_then(Value::as_str))
                .unwrap_or("-");
            facts.push(format!("{label} {subject}"));
        }
    }
    for r in plan["offRefs"].as_array().into_iter().flatten() {
        facts.push(format!(
            "off ref {} -> {} [{}]",
            text(&r["service"]),
            text(&r["target"]),
            list(&r["variables"]).join(",")
        ));
    }
    if let Some(storage) = plan.get("storage").filter(|s| !s.is_null()) {
        facts.push(format!("storage port={}", text(&storage["port"])));
    }
    facts
}

/// `of(plan)` against `of(base)`: the facts the plan lost (`-`) and gained (`+`), in that order.
pub fn delta(base: &Value, plan: &Value) -> Vec<String> {
    let (was, now) = (of(base), of(plan));
    let lost = was
        .iter()
        .filter(|f| !now.contains(f))
        .map(|f| format!("- {f}"));
    let gained = now
        .iter()
        .filter(|f| !was.contains(f))
        .map(|f| format!("+ {f}"));
    lost.chain(gained).collect()
}
