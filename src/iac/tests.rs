use serde_json::{Value, json};

use super::change_set::{DiffOptions, RAILWAY_CHANGE_SET_VERSION, diff_graphs, render_change_set};
use super::compiler::{
    CompileOptions, EnvironmentConfigToGraphOptions, IAC_PROJECT_FIELDS, IAC_RESOURCE_FIELDS,
    environment_config_to_graph, graph_to_environment_config, project_definition_to_graph,
    refused_deploy_value_diagnostics, unknown_field_diagnostics,
};
use super::eval::{
    EvalContext, IAC_FEATURES, PrContext, evaluate_file, evaluate_file_with_context,
};
use super::graph::RAILWAY_GRAPH_VERSION;
use super::partial::IacPartials;

fn graph_from(resources: Vec<Value>) -> super::graph::RailwayGraph {
    project_definition_to_graph(&json!({ "name": "app", "resources": resources }))
}

fn service(name: &str, extra: Value) -> Value {
    let mut node = json!({
        "address": format!("service.{name}"),
        "type": "service",
        "kind": "empty",
        "name": name,
    });
    if let Some(obj) = extra.as_object() {
        for (key, value) in obj {
            node[key] = value.clone();
        }
    }
    if node
        .get("source")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
        == Some("github")
    {
        node["kind"] = json!("github");
    }
    if node
        .get("source")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
        == Some("image")
    {
        node["kind"] = json!("docker-image");
    }
    node
}

fn github(repo: &str) -> Value {
    json!({ "type": "github", "repo": repo, "branch": "main" })
}

fn image(name: &str) -> Value {
    json!({ "type": "image", "image": name })
}

fn postgres(name: &str, region: Option<&str>) -> Value {
    let mut node = json!({
        "address": format!("database.{name}"),
        "type": "database",
        "kind": "database",
        "engine": "postgres",
        "name": name,
        "image": "ghcr.io/railwayapp-templates/postgres-ssl:18",
        "output": "DATABASE_URL",
        "defaultMountPath": "/var/lib/postgresql/data",
        "source": image("ghcr.io/railwayapp-templates/postgres-ssl:18"),
    });
    if let Some(region) = region {
        node["deploy"] = json!({ "multiRegionConfig": { region: { "numReplicas": 1 } } });
    }
    node
}

fn redis(name: &str) -> Value {
    json!({
        "address": format!("database.{name}"),
        "type": "database",
        "kind": "database",
        "engine": "redis",
        "name": name,
        "image": "railwayapp/redis:8.2",
        "output": "REDIS_URL",
        "defaultMountPath": "/bitnami",
        "source": image("railwayapp/redis:8.2"),
    })
}

fn volume(name: &str, config: Value) -> Value {
    json!({
        "address": format!("volume.{name}"),
        "type": "volume",
        "name": name,
        "config": config,
    })
}

fn bucket(name: &str, region: &str) -> Value {
    json!({
        "address": format!("bucket.{name}"),
        "type": "bucket",
        "name": name,
        "config": { "region": region },
    })
}

fn env_config(config: Value) -> super::graph::RailwayGraph {
    environment_config_to_graph(
        &config,
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            ..Default::default()
        },
    )
}

/// Import `config` with every service keyed by name and marked as deployed
/// from a template, which is how Railway-managed databases show up.
fn managed_db_config(config: Value) -> super::graph::RailwayGraph {
    let ids: Vec<&str> = config["services"]
        .as_object()
        .map(|services| services.keys().map(String::as_str).collect())
        .unwrap_or_default();
    environment_config_to_graph(
        &config,
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            template_service_ids_by_id: super::compiler::map_from_str(
                &ids.iter().map(|id| (*id, "tpl")).collect::<Vec<_>>(),
            ),
            ..Default::default()
        },
    )
}

#[test]
fn database_limits_and_pitr_round_trip_and_do_not_clear_when_omitted() {
    let current = managed_db_config(json!({
        "services": {
            "db": {
                "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                "deploy": {
                    "limitOverride": { "containers": { "cpu": 2, "memoryBytes": 2147483648_i64 } }
                },
                "variables": {
                    "POSTGRES_PASSWORD": { "value": "secret" },
                    "WAL_ARCHIVE_BUCKET": { "value": "archives" }
                }
            }
        }
    }));
    let db = &current.resources[0];
    assert_eq!(db["deploy"]["limitOverride"]["containers"]["cpu"], 2);
    assert!(db["variables"]["WAL_ARCHIVE_BUCKET"].is_object());
    assert!(db["variables"].get("POSTGRES_PASSWORD").is_none());

    let mut authored = postgres("db", None);
    authored["deploy"] = db["deploy"].clone();
    authored["variables"] = db["variables"].clone();
    let result = diff(&current, &graph_from(vec![authored]));
    assert!(result.changes.is_empty(), "{:?}", result.changes);

    let result = diff(&current, &graph_from(vec![postgres("db", None)]));
    assert!(
        !kinds(&result).iter().any(|kind| kind == "variable.delete"),
        "{:?}",
        result.changes
    );
    assert!(
        !result.changes.iter().any(|change| {
            change["field"].as_str() == Some("deploy")
                && change.to_string().contains("limitOverride")
        }),
        "{:?}",
        result.changes
    );

    let mut clear_limits = postgres("db", None);
    clear_limits["deploy"] = json!({ "limitOverride": null });
    let result = diff(&current, &graph_from(vec![clear_limits]));
    assert!(
        result
            .changes
            .iter()
            .any(|change| change["field"].as_str() == Some("deploy")),
        "{:?}",
        result.changes
    );

    let mut clear_pitr = postgres("db", None);
    clear_pitr["variables"] = json!({ "WAL_ARCHIVE_BUCKET": null });
    let result = diff(&current, &graph_from(vec![clear_pitr]));
    assert!(
        kinds(&result).iter().any(|kind| kind == "variable.delete"),
        "{:?}",
        result.changes
    );
}

fn diff(
    current: &super::graph::RailwayGraph,
    desired: &super::graph::RailwayGraph,
) -> super::change_set::ChangeSet {
    diff_graphs(DiffOptions {
        current,
        desired,
        reveal_values: false,
        partial: None,
        owners: None,
    })
}

#[test]
fn generated_secret_does_not_plan_a_change_when_the_variable_exists() {
    let current = graph_from(vec![service(
        "api",
        json!({
            "variables": {
                "SESSION_SECRET": { "type": "preserve", "generator": "secret(32)" }
            }
        }),
    )]);
    let desired = graph_from(vec![service(
        "api",
        json!({
            "variables": {
                "SESSION_SECRET": { "generator": "secret(32)", "isSealed": true }
            }
        }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty(), "{:?}", result.changes);

    // Older imports dropped the generator. Existence is still a no-op.
    let current = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "type": "preserve" } } }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty(), "{:?}", result.changes);
}

#[test]
fn generated_secret_still_plans_a_set_when_missing_or_rotated() {
    let current = graph_from(vec![service("api", json!({}))]);
    let desired = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "generator": "secret(32)" } } }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), vec!["variable.set".to_string()]);

    let current = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "type": "preserve", "generator": "secret(32)" } } }),
    )]);
    let desired = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "generator": "secret(32)", "rotate": "2026-12" } } }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), vec!["variable.set".to_string()]);

    // Removing rotate leaves the stored secret alone.
    let current = graph_from(vec![service(
        "api",
        json!({
            "variables": {
                "SESSION_SECRET": {
                    "type": "preserve",
                    "generator": "secret(32) rotate=2026-12"
                }
            }
        }),
    )]);
    let desired = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "generator": "secret(32)" } } }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty(), "{:?}", result.changes);
}

#[test]
fn sdk_wrapped_generated_secret_does_not_plan_a_change_when_the_variable_exists() {
    let desired = graph_from(vec![service(
        "api",
        json!({
            "variables": {
                "SESSION_SECRET": {
                    "type": "raw",
                    "value": { "generator": "secret(32)", "isSealed": true }
                }
            }
        }),
    )]);
    for current_variable in [
        json!({ "type": "preserve", "generator": "secret(32)" }),
        json!({ "type": "preserve" }),
        json!({ "type": "literal", "value": "handmade" }),
    ] {
        let current = graph_from(vec![service(
            "api",
            json!({ "variables": { "SESSION_SECRET": current_variable } }),
        )]);
        let result = diff(&current, &desired);
        assert!(result.changes.is_empty(), "{:?}", result.changes);
    }

    let current = graph_from(vec![service(
        "api",
        json!({ "variables": { "SESSION_SECRET": { "type": "preserve", "generator": "secret(32)" } } }),
    )]);
    let rotated = graph_from(vec![service(
        "api",
        json!({
            "variables": {
                "SESSION_SECRET": {
                    "type": "raw",
                    "value": { "generator": "secret(32)", "rotate": "2026-12" }
                }
            }
        }),
    )]);
    let result = diff(&current, &rotated);
    assert_eq!(kinds(&result), vec!["variable.set".to_string()]);

    let missing = graph_from(vec![service("api", json!({}))]);
    let result = diff(&missing, &desired);
    assert_eq!(kinds(&result), vec!["variable.set".to_string()]);
}

fn kinds(change_set: &super::change_set::ChangeSet) -> Vec<String> {
    change_set
        .changes
        .iter()
        .map(|change| {
            change
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

#[test]
fn emits_change_set_wire_version() {
    let current = graph_from(vec![]);
    let desired = graph_from(vec![service("web", json!({}))]);
    assert_eq!(RAILWAY_CHANGE_SET_VERSION, 1);
    assert_eq!(diff(&current, &desired).version, 1);
    assert_eq!(RAILWAY_GRAPH_VERSION, 1);
}

#[test]
fn numeric_replicas_are_count_only() {
    let graph = graph_from(vec![service(
        "web",
        json!({ "deploy": { "numReplicas": 1 } }),
    )]);
    let web = graph
        .resources
        .iter()
        .find(|r| r["address"] == "service.web")
        .unwrap();
    assert_eq!(web["deploy"], json!({ "numReplicas": 1 }));
    let config = graph_to_environment_config(&graph, &CompileOptions::default());
    assert_eq!(
        config["services"]["web"]["deploy"],
        json!({ "numReplicas": 1 })
    );
}

#[test]
fn count_only_replica_changes_keep_current_region() {
    let current = graph_from(vec![service(
        "web",
        json!({ "deploy": { "multiRegionConfig": { "us-east4": { "numReplicas": 1 } } } }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "deploy": { "numReplicas": 2 } }),
    )]);
    let change_set = diff(&current, &desired);
    assert_eq!(change_set.changes.len(), 1);
    assert_eq!(change_set.changes[0]["kind"], "resource.update");
    assert_eq!(change_set.changes[0]["field"], "deploy");
}

#[test]
fn null_build_command_clears_and_omission_does_not() {
    let current = graph_from(vec![service(
        "backend",
        json!({ "build": { "buildCommand": "npm run build" } }),
    )]);
    let omitted = graph_from(vec![service(
        "backend",
        json!({ "build": { "builder": "RAILPACK" } }),
    )]);
    let omitted_plan = diff(&current, &omitted);
    assert!(
        omitted_plan.changes.is_empty(),
        "{:?}",
        omitted_plan.changes
    );
    assert_eq!(omitted_plan.diagnostics.len(), 1);
    assert_eq!(omitted_plan.diagnostics[0].severity, "warning");
    assert!(omitted_plan.diagnostics[0].message.contains("leaves it"));
    assert!(omitted_plan.diagnostics[0].message.contains("null"));

    for command in [Value::Null, json!("")] {
        let cleared = graph_from(vec![service(
            "backend",
            json!({ "build": { "buildCommand": command } }),
        )]);
        let change_set = diff(&current, &cleared);
        assert_eq!(change_set.changes.len(), 1, "{:?}", change_set.changes);
        assert_eq!(change_set.changes[0]["field"], "build");
        assert!(change_set.changes[0]["after"]["buildCommand"].is_null());
    }

    let cleared = graph_from(vec![service(
        "backend",
        json!({ "build": { "builder": "DOCKERFILE" } }),
    )]);
    let still_null = graph_from(vec![service(
        "backend",
        json!({ "build": { "builder": "DOCKERFILE", "buildCommand": null } }),
    )]);
    assert!(
        diff(&cleared, &still_null).changes.is_empty(),
        "{:?}",
        diff(&cleared, &still_null).changes
    );
}

#[test]
fn cleared_build_command_does_not_replan() {
    let live = env_config(json!({
        "services": { "backend": { "source": { "repo": "acme/backend" } } }
    }));
    let desired = graph_from(vec![service(
        "backend",
        json!({ "source": github("acme/backend"), "build": { "buildCommand": null } }),
    )]);
    let change_set = diff(&live, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);

    // A builder the file never mentions does not keep the clear planned.
    let live = env_config(json!({
        "services": { "backend": {
            "source": { "repo": "acme/backend" },
            "build": { "builder": "NIXPACKS" }
        } }
    }));
    let change_set = diff(&live, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);
}

#[test]
fn image_service_leaves_an_omitted_stale_builder() {
    let live = env_config(json!({
        "services": { "imgproxy": {
            "source": { "image": "ghcr.io/imgproxy/imgproxy:v4" },
            "build": { "builder": "NIXPACKS", "dockerfilePath": "docker/Dockerfile" }
        } }
    }));
    let desired = graph_from(vec![service(
        "imgproxy",
        json!({ "source": image("ghcr.io/imgproxy/imgproxy:v4") }),
    )]);
    let change_set = diff(&live, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);
}

#[test]
fn null_builder_and_dockerfile_path_clear_and_converge() {
    let live = env_config(json!({
        "services": { "imgproxy": {
            "source": { "image": "ghcr.io/imgproxy/imgproxy:v4" },
            "build": { "builder": "NIXPACKS", "dockerfilePath": "docker/Dockerfile" }
        } }
    }));
    let desired = graph_from(vec![service(
        "imgproxy",
        json!({
            "source": image("ghcr.io/imgproxy/imgproxy:v4"),
            "build": { "builder": null, "dockerfilePath": null }
        }),
    )]);
    let change_set = diff(&live, &desired);
    assert_eq!(change_set.changes.len(), 1, "{:?}", change_set.changes);
    assert_eq!(change_set.changes[0]["field"], "build");
    assert!(change_set.changes[0]["after"]["builder"].is_null());
    assert!(change_set.changes[0]["after"]["dockerfilePath"].is_null());

    // Railway resets a null builder to RAILPACK, which it does not serialize.
    let applied = env_config(json!({
        "services": { "imgproxy": { "source": { "image": "ghcr.io/imgproxy/imgproxy:v4" } } }
    }));
    let change_set = diff(&applied, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);
}

#[test]
fn reasserts_a_custom_database_image_during_creation() {
    let current = graph_from(vec![]);
    let mut database = postgres("Postgres", Some("us-west2"));
    let pinned_image = "ghcr.io/railwayapp-templates/postgres-ssl:17";
    database["image"] = json!(pinned_image);
    database["source"] = image(pinned_image);
    let change_set = diff(&current, &graph_from(vec![database]));
    let changes = &change_set.changes;

    assert_eq!(
        kinds(&change_set),
        vec!["resource.create", "resource.update"]
    );
    assert_eq!(changes[1]["address"], "database.Postgres");
    assert_eq!(changes[1]["field"], "source");
    assert_eq!(changes[1]["after"], image(pinned_image));
}

/// A database node as a helper writes it: the engine's stock image.
fn helper_database(name: &str, engine: &str, stock_image: &str) -> Value {
    json!({
        "address": format!("database.{name}"),
        "type": "database",
        "kind": "database",
        "engine": engine,
        "name": name,
        "image": stock_image,
        "source": image(stock_image),
    })
}

#[test]
fn a_helper_image_over_railways_image_of_the_same_major_plans_nothing() {
    // Databases outside a cluster that run Railway's image of their engine: a
    // Redis the vulnerability patch moved to redis-sentinel, the Mongo template,
    // a Postgres or MySQL on its HA image. None carries a `clusterRole`.
    let current = managed_db_config(json!({
        "services": {
            "Postgres-1": { "source": { "image": "ghcr.io/railwayapp-templates/postgres-ha/postgres-patroni:18" } },
            "MySQL-2": { "source": { "image": "ghcr.io/railwayapp-templates/mysql-ha/mysql:9.7" } },
            "Redis": { "source": { "image": "ghcr.io/railwayapp-templates/redis-ha/redis-sentinel:8.2" } },
            "MongoDB": { "source": { "image": "ghcr.io/railwayapp-templates/mongo-ha/mongo:8.0" } }
        }
    }));
    let desired = graph_from(vec![
        helper_database("Postgres-1", "postgres", "postgres:18"),
        helper_database("MySQL-2", "mysql", "mysql:9"),
        helper_database("Redis", "redis", "redis:8.2"),
        helper_database("MongoDB", "mongo", "mongo:8"),
    ]);
    let change_set = diff(&current, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);
}

#[test]
fn a_database_image_of_another_major_or_engine_is_still_planned() {
    let current = managed_db_config(json!({
        "services": {
            "mysql-built": { "source": { "image": "ghcr.io/railwayapp-templates/mysql-ha/mysql:8.4" } }
        }
    }));
    for stated in ["mysql:9", "mariadb:8.4"] {
        let desired = graph_from(vec![helper_database("mysql-built", "mysql", stated)]);
        let change_set = diff(&current, &desired);
        assert_eq!(kinds(&change_set), vec!["resource.update"], "{stated}");
        assert_eq!(change_set.changes[0]["field"], "source", "{stated}");
    }
}

#[test]
fn another_publishers_image_of_the_same_engine_and_major_is_still_planned() {
    // `bitnami/redis` and `redis` are different images. Only Railway's own
    // image of an engine stands in for the stock one.
    for (running, stated) in [
        ("bitnami/redis:8.2", "redis:8.2"),
        ("redis:8.2", "bitnami/redis:8.2"),
        (
            "bitnami/redis:8.2",
            "ghcr.io/railwayapp-templates/redis-ha/redis-sentinel:8.2",
        ),
        (
            "ghcr.io/railwayapp-templates/redis-ha/redis-sentinel:8.2",
            "bitnami/redis:8.2",
        ),
        ("ghcr.io/acme/postgres:18", "postgres:18"),
        ("registry.example.com/mongo-ha/mongo:8.0", "mongo:8"),
    ] {
        let current = managed_db_config(json!({
            "services": { "db": { "source": { "image": running } } }
        }));
        let engine = super::compiler::database_engine_from_image(running).unwrap();
        let desired = graph_from(vec![helper_database("db", engine, stated)]);
        let change_set = diff(&current, &desired);
        assert_eq!(
            kinds(&change_set),
            vec!["resource.update"],
            "{running} -> {stated}"
        );
        assert_eq!(
            change_set.changes[0]["field"], "source",
            "{running} -> {stated}"
        );
    }
}

#[test]
fn project_pin_refuses_a_different_linked_project() {
    let pinned = "11111111-1111-1111-1111-111111111111";
    let linked = "22222222-2222-2222-2222-222222222222";
    let message = super::engine::project_pin_error(Some(pinned), linked).unwrap();
    assert!(message.contains(pinned));
    assert!(message.contains(linked));
    assert!(super::engine::project_pin_error(None, linked).is_none());
    assert!(super::engine::project_pin_error(Some(linked), linked).is_none());
    assert!(super::engine::project_pin_error(Some("  "), linked).is_none());

    let graph = project_definition_to_graph(&json!({
        "name": "app",
        "id": pinned,
        "resources": [],
    }));
    assert_eq!(graph.project.id.as_deref(), Some(pinned));
    assert!(
        unknown_field_diagnostics(&json!({
            "name": "app",
            "id": pinned,
            "resources": [],
        }))
        .is_empty()
    );
}

#[test]
fn limit_display_fields_and_unmentioned_disk_do_not_plan() {
    let current = graph_from(vec![service(
        "backend",
        json!({
            "deploy": {
                "limitOverride": {
                    "containers": {
                        "cpu": 1,
                        "cpuDescription": "1 vCPU",
                        "memoryBytes": 2147483648_i64,
                        "memoryDescription": "2 GB",
                        "diskBytes": 100000000000_i64,
                        "diskDescription": "100 GB"
                    }
                }
            }
        }),
    )]);
    let omitted = graph_from(vec![service(
        "backend",
        json!({ "deploy": { "numReplicas": 1 } }),
    )]);
    assert!(
        diff(&current, &omitted)
            .changes
            .iter()
            .all(|change| !change.to_string().contains("limitOverride")),
        "{:?}",
        diff(&current, &omitted).changes
    );

    let partial = graph_from(vec![service(
        "backend",
        json!({
            "deploy": {
                "limitOverride": {
                    "containers": { "cpu": 1, "memoryBytes": 2147483648_i64 }
                }
            }
        }),
    )]);
    assert!(
        diff(&current, &partial).changes.is_empty(),
        "{:?}",
        diff(&current, &partial).changes
    );

    let clear_disk = graph_from(vec![service(
        "backend",
        json!({
            "deploy": {
                "limitOverride": {
                    "containers": {
                        "cpu": 1,
                        "memoryBytes": 2147483648_i64,
                        "diskBytes": null
                    }
                }
            }
        }),
    )]);
    let change_set = diff(&current, &clear_disk);
    assert!(
        change_set.changes.iter().any(|change| {
            change["after"]["limitOverride"]["containers"]["diskBytes"].is_null()
        }),
        "{:?}",
        change_set.changes
    );
}

#[test]
fn single_replica_region_move_is_planned_and_settles() {
    let current = graph_from(vec![service(
        "web",
        json!({ "deploy": {
        "multiRegionConfig": { "us-east4": { "numReplicas": 1 } }
    } }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "deploy": {
        "multiRegionConfig": { "europe-west4": { "numReplicas": 1 } }
    } }),
    )]);
    let change_set = diff(&current, &desired);
    assert_eq!(change_set.changes.len(), 1);
    let change = &change_set.changes[0];
    assert_eq!(change["field"], "deploy");
    assert_eq!(
        change["after"]["multiRegionConfig"],
        json!({
            "europe-west4": { "numReplicas": 1 }
        })
    );
    let details = change["details"].to_string();
    assert!(details.contains("us-east4"), "{details}");
    assert!(details.contains("europe-west4"), "{details}");
    assert!(diff(&desired, &desired).changes.is_empty());
    let current_with_null_default = graph_from(vec![service(
        "web",
        json!({ "deploy": { "multiRegionConfig": {
            "europe-west4": { "numReplicas": 1, "stackerAssignment": null }
        } } }),
    )]);
    assert!(
        diff(&current_with_null_default, &desired)
            .changes
            .is_empty()
    );
}

#[test]
fn omitted_single_replica_region_remains_a_default() {
    let current = graph_from(vec![service(
        "web",
        json!({ "deploy": {
        "multiRegionConfig": { "us-east4": { "numReplicas": 1 } }
    } }),
    )]);
    let desired = graph_from(vec![service("web", json!({}))]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn dockerfile_build_defaults_do_not_drift() {
    let current = graph_from(vec![service(
        "backend",
        json!({ "build": { "builder": "DOCKERFILE", "dockerfilePath": "Dockerfile", "buildCommand": "" } }),
    )]);
    let desired = graph_from(vec![service(
        "backend",
        json!({ "build": { "builder": "DOCKERFILE" } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn default_restart_policy_does_not_drift() {
    // The API returns null for default restart policy fields (ON_FAILURE / 10),
    // so the current graph has no restart fields. The desired graph explicitly
    // declares the defaults. The plan should be empty.
    let current = graph_from(vec![service("web", json!({ "deploy": {} }))]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "deploy": { "restartPolicyType": "ON_FAILURE", "restartPolicyMaxRetries": 10 } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn non_default_restart_policy_is_planned() {
    let current = graph_from(vec![service("web", json!({ "deploy": {} }))]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "deploy": { "restartPolicyType": "NEVER" } }),
    )]);
    assert_eq!(diff(&current, &desired).changes.len(), 1);
    assert_eq!(diff(&current, &desired).changes[0]["field"], "deploy");
}

#[test]
fn default_sleep_application_does_not_drift() {
    let current = env_config(json!({
        "services": { "api": { "source": { "image": "ghcr.io/acme/api:1" } } }
    }));
    let desired = graph_from(vec![service(
        "api",
        json!({ "source": image("ghcr.io/acme/api:1"), "deploy": { "sleepApplication": false } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn empty_watch_patterns_do_not_drift() {
    let current = env_config(json!({
        "services": { "engine": { "source": { "image": "ghcr.io/acme/engine:1" } } }
    }));
    let desired = graph_from(vec![service(
        "engine",
        json!({ "source": image("ghcr.io/acme/engine:1"), "build": { "watchPatterns": [] } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn volume_upsize_is_safe_and_a_smaller_size_in_the_file_is_not_planned() {
    let small = graph_from(vec![volume("data", json!({ "sizeMB": 1024 }))]);
    let large = graph_from(vec![volume("data", json!({ "sizeMB": 2048 }))]);
    assert_eq!(diff(&small, &large).changes[0]["severity"], "safe");

    // The volume grew outside the file (auto-grow, the dashboard). Railway
    // rejects a shrink, so the plan keeps the live size and warns.
    let grown = diff(&large, &small);
    assert!(grown.changes.is_empty(), "{:?}", grown.changes);
    assert!(grown.diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == "warning"
            && diagnostic.path == "resources.volume.data.config.sizeMB"
            && diagnostic
                .message
                .contains("2048MB on Railway and 1024MB in the file")
    }));

    // Another field still changes, and the change carries the live size.
    let alerts = graph_from(vec![volume(
        "data",
        json!({ "sizeMB": 1024, "alerts": { "usage": { "90": {} } } }),
    )]);
    let change = &diff(&large, &alerts).changes[0];
    assert_eq!(change["severity"], "safe");
    assert_eq!(change["after"]["sizeMB"], 2048);
}

#[test]
fn database_volume_that_grew_outside_the_file_is_not_shrunk() {
    let mut live = postgres("db", Some("us-west2"));
    live["volume"] = json!({ "sizeMB": 51000, "region": "us-west2" });
    let mut declared = postgres("db", Some("us-west2"));
    declared["volume"] = json!({ "sizeMB": 50000, "region": "us-west2" });

    let plan = diff(&graph_from(vec![live]), &graph_from(vec![declared]));
    assert!(plan.changes.is_empty(), "{:?}", plan.changes);
    assert!(plan.diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == "warning"
            && diagnostic.path == "resources.database.db.volume.sizeMB"
            && diagnostic
                .message
                .contains("51000MB on Railway and 50000MB in the file")
    }));
}

#[test]
fn shared_variable_references_compile() {
    let graph = graph_from(vec![service(
        "web",
        json!({
            "variables": {
                "API_KEY": { "type": "sharedReference", "name": "API_KEY" },
                "DASHED": { "type": "sharedReference", "name": "DASHED-KEY" }
            }
        }),
    )]);
    let config = graph_to_environment_config(&graph, &CompileOptions::default());
    assert_eq!(
        config["services"]["web"]["variables"],
        json!({
            "API_KEY": { "value": "${{shared.API_KEY}}" },
            "DASHED": { "value": "${{shared.DASHED-KEY}}" }
        })
    );
}

#[test]
fn database_region_maps_to_service_and_volume() {
    let graph = graph_from(vec![postgres("db", Some("europe-west4"))]);
    let config = graph_to_environment_config(
        &graph,
        &CompileOptions {
            service_ids_by_name: super::compiler::map_from_str(&[("db", "service-id")]),
            volume_ids_by_service_name: super::compiler::map_from_str(&[("db", "volume-id")]),
            existing_service_ids: vec!["service-id".into()],
            ..Default::default()
        },
    );
    assert_eq!(
        config["services"]["service-id"]["deploy"]["multiRegionConfig"],
        json!({ "europe-west4": { "numReplicas": 1 } })
    );
    assert_eq!(config["volumes"]["volume-id"]["region"], "europe-west4");
}

#[test]
fn database_volume_round_trips_and_attachments_do_not() {
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "db-id": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": {
                        "multiRegionConfig": { "europe-west4-drams3a": { "numReplicas": 1 } },
                        "requiredMountPath": "/var/lib/postgresql/data"
                    },
                    "volumeMounts": { "vol-id": { "mountPath": "/var/lib/postgresql/data" } }
                }
            },
            "volumes": {
                "vol-id": {
                    "sizeMB": 50000,
                    "region": "europe-west4-drams3a",
                    "alerts": { "usage": { "80": {}, "95": {}, "100": {} } },
                    "allowOnlineResize": true
                }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("db-id", "Postgres")]),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-id", "postgres-volume")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl-postgres")]),
            ..Default::default()
        },
    );
    let mut declared = postgres("Postgres", Some("europe-west4-drams3a"));
    declared["volume"] = json!({ "sizeMB": 50000 });
    let desired = graph_from(vec![declared]);
    assert!(
        diff(&current, &desired).changes.is_empty(),
        "{:?}",
        diff(&current, &desired).changes
    );

    let mut attached = postgres("Postgres", Some("europe-west4-drams3a"));
    attached["volumeAttachments"] = json!({
        "postgres-volume": {
            "volume": "volume.postgres-volume",
            "mountPath": "/var/lib/postgresql/data"
        }
    });
    let dirty = diff(&current, &graph_from(vec![attached]));
    assert!(dirty.changes.is_empty());
    assert!(dirty.diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == "error" && diagnostic.message.contains("volumeAttachments")
    }));
}

#[test]
fn database_backup_schedules_are_read_from_the_mount_and_planned() {
    let live = |schedules: Value| {
        let mut mount = json!({ "mountPath": "/var/lib/postgresql/data" });
        if !schedules.is_null() {
            mount["backupSchedules"] = schedules;
        }
        environment_config_to_graph(
            &json!({
                "services": {
                    "db-id": {
                        "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                        "deploy": {
                            "multiRegionConfig": { "us-west2": { "numReplicas": 1 } },
                            "requiredMountPath": "/var/lib/postgresql/data"
                        },
                        "volumeMounts": { "vol-id": mount }
                    }
                },
                "volumes": { "vol-id": { "sizeMB": 50000, "region": "us-west2" } }
            }),
            &EnvironmentConfigToGraphOptions {
                project_name: Some("app".into()),
                service_names_by_id: super::compiler::map_from_str(&[("db-id", "Postgres")]),
                volume_names_by_id: super::compiler::map_from_str(&[("vol-id", "postgres-volume")]),
                template_service_ids_by_id: super::compiler::map_from_str(&[(
                    "db-id",
                    "tpl-postgres",
                )]),
                ..Default::default()
            },
        )
    };
    let declared = |schedules: Value| {
        let mut db = postgres("Postgres", Some("us-west2"));
        db["volume"] = json!({ "backupSchedules": schedules });
        graph_from(vec![db])
    };
    let database = |graph: &super::graph::RailwayGraph| {
        graph
            .resources
            .iter()
            .find(|resource| resource["address"] == "database.Postgres")
            .cloned()
            .unwrap()
    };

    // Read back sorted, so pull writes them and the next plan is clean.
    let scheduled = live(json!(["WEEKLY", "DAILY"]));
    assert_eq!(
        database(&scheduled)["volume"]["backupSchedules"],
        json!(["DAILY", "WEEKLY"])
    );
    assert!(
        diff(&scheduled, &declared(json!(["WEEKLY", "DAILY"])))
            .changes
            .is_empty()
    );
    assert!(
        database(&live(Value::Null))["volume"]
            .get("backupSchedules")
            .is_none()
    );
    assert!(
        diff(&live(Value::Null), &declared(json!([])))
            .changes
            .is_empty()
    );

    // Adding one is a change on the database's volume.
    let added = diff(&live(Value::Null), &declared(json!(["DAILY"])));
    assert_eq!(added.changes.len(), 1, "{:?}", added.changes);
    assert_eq!(added.changes[0]["field"], "volume");
    assert_eq!(added.changes[0]["severity"], "safe");
    assert_eq!(
        added.changes[0]["after"]["backupSchedules"],
        json!(["DAILY"])
    );

    // Dropping a live one is planned as a removal: the list in the file is the
    // whole list, and Railway removes the kinds it leaves out.
    let dropped = diff(&scheduled, &declared(json!(["DAILY"])));
    assert!(dropped.diagnostics.is_empty(), "{:?}", dropped.diagnostics);
    assert_eq!(dropped.changes.len(), 1, "{:?}", dropped.changes);
    assert_eq!(dropped.changes[0]["severity"], "destructive");
    assert_eq!(
        dropped.changes[0]["before"]["backupSchedules"],
        json!(["DAILY", "WEEKLY"])
    );
    assert_eq!(
        dropped.changes[0]["after"]["backupSchedules"],
        json!(["DAILY"])
    );

    // Dropping them all sends the empty list, which is what states it.
    let cleared = diff(&scheduled, &declared(json!([])));
    assert_eq!(cleared.changes.len(), 1, "{:?}", cleared.changes);
    assert_eq!(cleared.changes[0]["severity"], "destructive");
    assert_eq!(cleared.changes[0]["after"]["backupSchedules"], json!([]));

    // No list in the file states nothing: the live schedules stay.
    let mut silent = postgres("Postgres", Some("us-west2"));
    silent["volume"] = json!({ "sizeMB": 50000 });
    assert!(
        diff(&scheduled, &graph_from(vec![silent]))
            .changes
            .is_empty()
    );
}

#[test]
fn database_region_change_is_destructive() {
    let current = graph_from(vec![postgres("db", Some("us-west2"))]);
    let desired = graph_from(vec![postgres("db", Some("europe-west4"))]);
    let change = &diff(&current, &desired).changes[0];
    assert_eq!(change["severity"], "destructive");
    assert_eq!(change["summary"], "Move database db to europe-west4");
}

#[test]
fn imported_database_without_explicit_region_is_clean() {
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "db-id": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": {
                        "multiRegionConfig": { "us-east4-eqdc4a": { "numReplicas": 1 } },
                        "requiredMountPath": "/var/lib/postgresql/data"
                    },
                    "volumeMounts": { "vol-id": { "mountPath": "/var/lib/postgresql/data" } }
                }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("db-id", "postgres")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl-postgres")]),
            ..Default::default()
        },
    );
    let desired = graph_from(vec![postgres("postgres", None)]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn custom_domain_registration_is_diagnosed() {
    let current = env_config(json!({ "services": {} }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "networking": { "customDomains": { "app.example.com": { "port": 8080 } } } }),
    )]);
    let result = diff(&current, &desired);
    assert!(!result.changes.iter().any(|c| c["kind"] == "domain.create"));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("not supported"))
    );
}

#[test]
fn removed_custom_domain_is_not_diagnosed() {
    let current = env_config(json!({ "services": {} }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "networking": { "customDomains": { "app.example.com": null } } }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert!(result.changes.iter().all(|c| c["kind"] != "domain.create"));
}

#[test]
fn existing_custom_domains_are_plan_clean() {
    let current = environment_config_to_graph(
        &json!({ "services": { "web": {} } }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            custom_domains_by_service_id: {
                let mut map = serde_json::Map::new();
                map.insert("web".into(), json!({ "app.example.com": {} }));
                map
            },
            ..Default::default()
        },
    );
    let desired = graph_from(vec![service(
        "web",
        json!({ "networking": { "customDomains": { "app.example.com": {} } } }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty());
    assert!(result.diagnostics.is_empty());
}

fn imported_postgres(networking: Option<Value>) -> super::graph::RailwayGraph {
    let mut service = json!({
        "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
        "deploy": {
            "multiRegionConfig": { "us-east4-eqdc4a": { "numReplicas": 1 } },
            "requiredMountPath": "/var/lib/postgresql/data"
        },
        "volumeMounts": { "vol-id": { "mountPath": "/var/lib/postgresql/data" } }
    });
    if let Some(networking) = networking {
        service["networking"] = networking;
    }
    environment_config_to_graph(
        &json!({ "services": { "db-id": service } }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("db-id", "postgres")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl-postgres")]),
            ..Default::default()
        },
    )
}

fn with_networking(mut node: Value, networking: Value) -> Value {
    node["networking"] = networking;
    node
}

#[test]
fn empty_database_tcp_proxies_converge_when_no_proxy_exists() {
    let current = imported_postgres(None);
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": {} }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());

    let current = managed_db_config(json!({
        "services": {
            "cache": {
                "source": { "image": "railwayapp/redis:8.2" },
                "deploy": { "requiredMountPath": "/bitnami" }
            }
        }
    }));
    let desired = graph_from(vec![with_networking(
        redis("cache"),
        json!({ "tcpProxies": {} }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn redis_image_without_template_provenance_imports_as_service() {
    let current = env_config(json!({
        "services": { "cache": { "source": { "image": "redis:7" } } }
    }));
    let cache = &current.resources[0];
    assert_eq!(cache["address"], "service.cache");
    assert_eq!(cache["type"], "service");
    assert_eq!(cache["source"], image("redis:7"));

    let desired = graph_from(vec![service(
        "cache",
        json!({ "source": image("redis:7") }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn redis_image_with_template_provenance_imports_as_database() {
    let current = managed_db_config(json!({
        "services": { "cache": { "source": { "image": "railwayapp/redis:8.2" } } }
    }));
    let cache = &current.resources[0];
    assert_eq!(cache["address"], "database.cache");
    assert_eq!(cache["engine"], "redis");
}

#[test]
fn service_declared_over_managed_database_is_not_replaced() {
    let current = managed_db_config(json!({
        "services": { "cache": { "source": { "image": "railwayapp/redis:8.2" } } }
    }));
    let desired = graph_from(vec![service(
        "cache",
        json!({ "source": image("railwayapp/redis:8.2") }),
    )]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty());
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].severity, "warning");
    assert_eq!(result.diagnostics[0].path, "resources.service.cache");

    // Edits on the mismatched pair still apply as the same service.
    let desired = graph_from(vec![service(
        "cache",
        json!({
            "source": image("railwayapp/redis:8.2"),
            "variables": { "MAXMEMORY": { "type": "literal", "value": "1gb" } }
        }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(result.diagnostics.len(), 1);
    assert_only_variable_set(&result, "MAXMEMORY", "service.cache");

    // And the other way round: a plain service declared as database().
    let current = env_config(json!({
        "services": { "cache": { "source": { "image": "railwayapp/redis:8.2" } } }
    }));
    let result = diff(&current, &graph_from(vec![redis("cache")]));
    assert!(result.changes.is_empty());
    assert_eq!(result.diagnostics.len(), 1);

    let mut cache = redis("cache");
    cache["variables"] = json!({ "MAXMEMORY": { "type": "literal", "value": "1gb" } });
    let result = diff(&current, &graph_from(vec![cache]));
    assert_eq!(result.diagnostics.len(), 1);
    assert_only_variable_set(&result, "MAXMEMORY", "database.cache");
}

fn assert_only_variable_set(result: &super::change_set::ChangeSet, variable: &str, address: &str) {
    assert_eq!(kinds(result), vec!["variable.set".to_string()]);
    assert_eq!(result.changes[0]["variable"], variable);
    assert_eq!(result.changes[0]["address"], address);
}

#[test]
fn imported_database_keeps_its_tcp_proxy() {
    let current = imported_postgres(Some(json!({ "tcpProxies": { "5432": {} } })));
    let database = current
        .resources
        .iter()
        .find(|resource| resource["address"] == "database.postgres")
        .unwrap();
    assert_eq!(
        database["networking"],
        json!({ "tcpProxies": { "5432": {} } })
    );

    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": { "5432": {} } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn unauthored_database_networking_is_not_drift() {
    let current = imported_postgres(Some(json!({ "tcpProxies": { "5432": {} } })));
    let desired = graph_from(vec![postgres("postgres", None)]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn empty_tcp_proxies_warn_instead_of_planning_a_removal_the_apply_skips() {
    let current = imported_postgres(Some(json!({ "tcpProxies": { "5432": {} } })));
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": {} }),
    )]);
    let change_set = diff(&current, &desired);
    assert!(change_set.changes.is_empty());
    let warning = &change_set.diagnostics[0];
    assert_eq!(warning.severity, "warning");
    assert_eq!(
        warning.path,
        "resources.database.postgres.networking.tcpProxies"
    );
    assert!(warning.message.contains(r#"{ "5432": null }"#));
}

#[test]
fn a_null_tcp_proxy_entry_plans_the_removal_and_converges() {
    let current = imported_postgres(Some(json!({ "tcpProxies": { "5432": {} } })));
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": { "5432": null } }),
    )]);
    let change_set = diff(&current, &desired);
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    let change = &change_set.changes[0];
    assert_eq!(change["field"], "networking");
    assert_eq!(change["summary"], "Update postgres networking");
    assert_eq!(change["before"], json!({ "tcpProxies": { "5432": {} } }));
    // The apply is sent the block as written, so the `null` entry survives to
    // the server — that entry is what deletes the proxy.
    assert_eq!(change["after"], json!({ "tcpProxies": { "5432": null } }));
    assert!(change_set.diagnostics.is_empty());

    // The proxy is gone; the same file has nothing left to do.
    let current = imported_postgres(None);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn omitted_networking_keys_keep_what_railway_has() {
    let current = imported_postgres(Some(json!({
        "privateNetworkEndpoint": "postgres",
        "tcpProxies": { "5432": {} }
    })));
    // tcpProxies left out: the apply never touches the proxy.
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "privateNetworkEndpoint": "postgres" }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
    // privateNetworkEndpoint left out: the apply never touches the endpoint.
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": { "5432": {} } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn service_tcp_empty_warns_about_a_proxy_it_cannot_remove() {
    let current = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1.2.3" },
                "networking": { "tcpProxies": { "8080": {} } }
            }
        }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1.2.3"),
            "networking": { "tcpProxies": {} }
        }),
    )]);
    let change_set = diff(&current, &desired);
    assert!(change_set.changes.is_empty());
    assert_eq!(change_set.diagnostics[0].severity, "warning");
    assert!(
        change_set.diagnostics[0]
            .message
            .contains(r#"{ "8080": null }"#)
    );
}

#[test]
fn public_database_declaration_plans_the_proxy() {
    let current = imported_postgres(None);
    let desired = graph_from(vec![with_networking(
        postgres("postgres", None),
        json!({ "tcpProxies": { "5432": {} } }),
    )]);
    let change_set = diff(&current, &desired);
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    assert_eq!(
        change_set.changes[0]["after"],
        json!({ "tcpProxies": { "5432": {} } })
    );
}

#[test]
fn empty_service_tcp_proxies_converge_when_no_proxy_exists() {
    let current = env_config(json!({
        "services": { "web": { "source": { "image": "ghcr.io/acme/web:1.2.3" } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1.2.3"),
            "networking": { "tcpProxies": {} }
        }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn round_tripped_config_plans_no_changes() {
    let desired = graph_from(vec![
        service(
            "web",
            json!({
                "source": github("railwayapp/demo"),
                "variables": { "PUBLIC_FLAG": { "type": "literal", "value": "on" } }
            }),
        ),
        service(
            "worker",
            json!({ "source": image("ghcr.io/acme/worker:1.2.3") }),
        ),
    ]);
    let current = environment_config_to_graph(
        &graph_to_environment_config(&desired, &CompileOptions::default()),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            ..Default::default()
        },
    );
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn pulled_reference_variable_plans_no_changes() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/web:1" },
            "variables": {
                "DATABASE_URL": { "value": "${{Postgres.DATABASE_URL}}" },
                "API_URL": { "value": "https://${{api.RAILWAY_PRIVATE_DOMAIN}}:${{api.PORT}}" }
            }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "variables": {
                "DATABASE_URL": { "type": "literal", "value": "${{Postgres.DATABASE_URL}}" },
                "API_URL": { "type": "literal", "value": "https://${{api.RAILWAY_PRIVATE_DOMAIN}}:${{api.PORT}}" }
            }
        }),
    )]);
    let change_set = diff(&current, &desired);
    assert!(change_set.changes.is_empty(), "{:?}", change_set.changes);
}

#[test]
fn variable_details_hide_unread_values_and_show_references() {
    let masked = env_config(json!({
        "services": { "worker": {
            "source": { "image": "ghcr.io/acme/worker:1" },
            "variables": { "LOG_LEVEL": { "value": null }, "DATABASE_URL": { "value": null } }
        } }
    }));
    let desired = graph_from(vec![service(
        "worker",
        json!({
            "source": image("ghcr.io/acme/worker:1"),
            "variables": {
                "LOG_LEVEL": { "type": "literal", "value": "debug" },
                "DATABASE_URL": { "type": "literal", "value": "${{Postgres.DATABASE_URL}}" }
            }
        }),
    )]);
    let details = |change_set: &super::change_set::ChangeSet, key: &str| {
        change_set
            .changes
            .iter()
            .find(|change| change["variable"] == key)
            .unwrap()["details"][0]
            .as_str()
            .unwrap()
            .to_string()
    };
    let change_set = diff(&masked, &desired);
    assert_eq!(
        details(&change_set, "LOG_LEVEL"),
        "worker.LOG_LEVEL («hidden» → «hidden»)"
    );
    assert_eq!(
        details(&change_set, "DATABASE_URL"),
        "worker.DATABASE_URL («hidden» → \"${{Postgres.DATABASE_URL}}\")"
    );

    let decrypted = env_config(json!({
        "services": { "worker": {
            "source": { "image": "ghcr.io/acme/worker:1" },
            "variables": {
                "LOG_LEVEL": { "value": "debug" },
                "DATABASE_URL": { "value": "${{Postgres2.DATABASE_URL}}" }
            }
        } }
    }));
    let change_set = diff(&decrypted, &desired);
    assert_eq!(change_set.changes.len(), 1, "{:?}", change_set.changes);
    assert_eq!(
        details(&change_set, "DATABASE_URL"),
        "worker.DATABASE_URL (\"${{Postgres2.DATABASE_URL}}\" → \"${{Postgres.DATABASE_URL}}\")"
    );
}

#[test]
fn tracing_round_trips_and_false_switches_are_not_drift() {
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "tracing": { "enabled": true, "autoInstrumentation": true }
        }),
    )]);
    let compiled = graph_to_environment_config(&desired, &CompileOptions::default());
    assert_eq!(
        compiled["services"]["web"]["tracing"],
        json!({ "enabled": true, "autoInstrumentation": true })
    );
    let current = environment_config_to_graph(
        &compiled,
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            ..Default::default()
        },
    );
    assert!(diff(&current, &desired).changes.is_empty());

    // Railway serialises an untraced service without a block; an authored
    // `{ enabled: false }` means the same thing.
    let current = env_config(json!({
        "services": { "web": { "source": { "image": "ghcr.io/acme/web:1" } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1"), "tracing": { "enabled": false } }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn tracing_changes_plan_an_update_with_the_right_deploy_effect() {
    let current = env_config(json!({
        "services": { "web": { "source": { "image": "ghcr.io/acme/web:1" } } }
    }));

    let enable = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1"), "tracing": { "enabled": true } }),
    )]);
    let result = diff(&current, &enable);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["field"], "tracing");
    assert_eq!(result.changes[0]["after"], json!({ "enabled": true }));
    assert_eq!(result.changes[0]["deployEffect"], "deploy");

    let auto_only = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "tracing": { "autoInstrumentation": true }
        }),
    )]);
    let result = diff(&current, &auto_only);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["deployEffect"], "none");

    let traced = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1" },
                "tracing": { "enabled": true, "autoInstrumentation": true }
            }
        }
    }));
    let untraced = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1") }),
    )]);
    let result = diff(&traced, &untraced);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["field"], "tracing");
    assert!(result.changes[0]["after"].is_null());
    assert_eq!(result.changes[0]["deployEffect"], "deploy");
}

#[test]
fn new_service_carries_tracing_on_the_create() {
    let current = env_config(json!({ "services": {} }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1"), "tracing": { "enabled": true } }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), vec!["resource.create"]);
    assert_eq!(
        result.changes[0]["resource"]["tracing"],
        json!({ "enabled": true })
    );
}

#[test]
fn cdn_round_trips_and_default_knobs_are_not_drift() {
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "cdn": { "enabled": true, "htmlCaching": "force" }
        }),
    )]);
    let compiled = graph_to_environment_config(&desired, &CompileOptions::default());
    assert_eq!(
        compiled["services"]["web"]["cdn"],
        json!({ "enabled": true, "htmlCaching": "force" })
    );
    let current = environment_config_to_graph(
        &compiled,
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            ..Default::default()
        },
    );
    assert!(diff(&current, &desired).changes.is_empty());

    // Railway serialises only the knobs that differ from the edge defaults;
    // an authored default means the same thing as leaving it out.
    let current = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1" },
                "cdn": { "enabled": true }
            }
        }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "cdn": {
                "enabled": true,
                "defaultTtlSeconds": 7200,
                "htmlCaching": "auto",
                "staleWhileRevalidate": true,
                "purgeOnDeploy": "html"
            }
        }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());

    // An uncached service has no block; `enabled: false` means the same
    // thing, whatever other knobs sit beside it.
    let current = env_config(json!({
        "services": { "web": { "source": { "image": "ghcr.io/acme/web:1" } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "cdn": { "enabled": false, "htmlCaching": "force" }
        }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn cdn_changes_plan_an_update_without_a_deploy() {
    let current = env_config(json!({
        "services": { "web": { "source": { "image": "ghcr.io/acme/web:1" } } }
    }));

    let enable = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1"), "cdn": { "enabled": true } }),
    )]);
    let result = diff(&current, &enable);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["field"], "cdn");
    assert_eq!(result.changes[0]["after"], json!({ "enabled": true }));
    assert_eq!(result.changes[0]["deployEffect"], "none");

    let cached = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1" },
                "cdn": { "enabled": true, "purgeOnDeploy": "all" }
            }
        }
    }));
    let retuned = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "cdn": { "enabled": true, "purgeOnDeploy": "off", "defaultTtlSeconds": 60 }
        }),
    )]);
    let result = diff(&cached, &retuned);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["field"], "cdn");
    assert_eq!(result.changes[0]["deployEffect"], "none");
    assert_eq!(
        result.changes[0]["details"],
        json!([
            "cdn.defaultTtlSeconds (null → 60)",
            "cdn.purgeOnDeploy (\"all\" → \"off\")"
        ])
    );

    let uncached = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/web:1") }),
    )]);
    let result = diff(&cached, &uncached);
    assert_eq!(kinds(&result), vec!["resource.update"]);
    assert_eq!(result.changes[0]["field"], "cdn");
    assert!(result.changes[0]["after"].is_null());
    assert_eq!(result.changes[0]["deployEffect"], "none");
}

#[test]
fn new_service_carries_cdn_on_the_create() {
    let current = env_config(json!({ "services": {} }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "cdn": { "enabled": true, "htmlCaching": "never" }
        }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), vec!["resource.create"]);
    assert_eq!(
        result.changes[0]["resource"]["cdn"],
        json!({ "enabled": true, "htmlCaching": "never" })
    );
}

#[test]
fn template_database_start_command_does_not_churn() {
    let current = managed_db_config(json!({
        "services": {
            "cache": {
                "source": { "image": "ghcr.io/railwayapp-templates/redis:8" },
                "deploy": {
                    "requiredMountPath": "/data",
                    "startCommand": "/bin/sh -c \"exec docker-entrypoint.sh redis-server --requirepass $REDIS_PASSWORD\""
                }
            }
        }
    }));
    let desired = graph_from(vec![redis("cache")]);
    assert!(diff(&current, &desired).changes.is_empty());
}

const REDIS_TEMPLATE_START: &str = "/bin/sh -c \"rm -rf $RAILWAY_VOLUME_MOUNT_PATH/lost+found/ && exec docker-entrypoint.sh redis-server --requirepass $REDIS_PASSWORD --save 60 1 --dir $RAILWAY_VOLUME_MOUNT_PATH\"";

/// A template Redis as Railway reports it: `required` is the requirement
/// stamped on the instance, `mounted` is where each of its volumes sits.
fn imported_redis(
    image: &str,
    start: Option<&str>,
    required: Option<&str>,
    mounted: &[&str],
) -> super::graph::RailwayGraph {
    let mut deploy = json!({ "multiRegionConfig": { "us-east4-eqdc4a": { "numReplicas": 1 } } });
    if let Some(start) = start {
        deploy["startCommand"] = json!(start);
    }
    if let Some(required) = required {
        deploy["requiredMountPath"] = json!(required);
    }
    let mut service = json!({ "source": { "image": image }, "deploy": deploy });
    let mut volumes = json!({});
    let mut volume_names = Vec::new();
    for (index, path) in mounted.iter().enumerate() {
        let id = format!("vol-{index}");
        service["volumeMounts"][&id] = json!({ "mountPath": path });
        volumes[&id] = json!({ "sizeMB": 5000, "region": "us-east4-eqdc4a" });
        volume_names.push((id, format!("redis-volume-{index}")));
    }
    environment_config_to_graph(
        &json!({ "services": { "redis-id": service }, "volumes": volumes }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("redis-id", "Redis")]),
            volume_names_by_id: super::compiler::map_from_str(
                &volume_names
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str()))
                    .collect::<Vec<_>>(),
            ),
            template_service_ids_by_id: super::compiler::map_from_str(&[("redis-id", "tpl-redis")]),
            ..Default::default()
        },
    )
}

/// What a `redis()` or `database()` call compiles to for this image and mount path.
fn declared_redis(image_name: &str, mount_path: &str) -> super::graph::RailwayGraph {
    let mut node = redis("Redis");
    node["image"] = json!(image_name);
    node["source"] = image(image_name);
    node["defaultMountPath"] = json!(mount_path);
    graph_from(vec![node])
}

/// Every image and mount path a `redis()` helper has shipped, and the pair a
/// file can spell out with `database()`.
const REDIS_HELPER_DEFAULTS: &[(&str, &str)] = &[
    ("railwayapp/redis:8.2", "/bitnami"),
    ("redis:8.2", "/bitnami"),
    ("redis:8.2", "/data"),
];

#[test]
fn healthy_template_redis_plans_nothing_under_every_helper_default() {
    let healthy = [
        // The current template, with and without a stamped requirement.
        imported_redis("redis:8.2", Some(REDIS_TEMPLATE_START), None, &["/data"]),
        imported_redis(
            "redis:8.2.1",
            Some(REDIS_TEMPLATE_START),
            Some("/data"),
            &["/data"],
        ),
        // The Bitnami mirror template, with and without a stamped requirement.
        imported_redis(
            "railwayapp/redis:8.2",
            None,
            Some("/bitnami"),
            &["/bitnami"],
        ),
        imported_redis("railwayapp/redis:8.2", None, None, &["/bitnami"]),
    ];
    for current in &healthy {
        for (image_name, mount_path) in REDIS_HELPER_DEFAULTS {
            let result = diff(current, &declared_redis(image_name, mount_path));
            assert!(
                result.changes.is_empty() && result.diagnostics.is_empty(),
                "{image_name} at {mount_path} against {}: {:?} {:?}",
                current.resources[0],
                result.changes,
                result.diagnostics
            );
        }
    }
}

#[test]
fn stale_database_mount_requirement_follows_the_mounted_volume() {
    // The instance was created requiring /bitnami; its volume has since been
    // moved to /data, where the file says it belongs. Every deploy is refused
    // until the requirement follows.
    let current = imported_redis(
        "redis:8.2",
        Some(REDIS_TEMPLATE_START),
        Some("/bitnami"),
        &["/data"],
    );
    let result = diff(&current, &declared_redis("redis:8.2", "/data"));
    assert_eq!(kinds(&result), vec!["resource.update"]);
    let change = &result.changes[0];
    assert_eq!(change["address"], "database.Redis");
    assert_eq!(change["field"], "deploy");
    assert_eq!(change["severity"], "safe");
    assert_eq!(change["summary"], "Update Redis deploy.requiredMountPath");
    assert_eq!(
        change["details"],
        json!(["deploy.requiredMountPath (\"/bitnami\" → \"/data\")"])
    );
    // Backboard clears every key `before` holds and `after` omits, so the
    // region and the start command must not ride along.
    assert_eq!(change["before"], json!({ "requiredMountPath": "/bitnami" }));
    assert_eq!(change["after"], json!({ "requiredMountPath": "/data" }));
    assert!(result.diagnostics.is_empty());
}

#[test]
fn database_mount_requirement_is_planned_only_onto_the_mounted_volume() {
    let cases = [
        // The file names another path than the volume's: nothing to follow.
        (
            imported_redis("redis:8.2", None, Some("/bitnami"), &["/data"]),
            "/bitnami",
        ),
        // No stamped requirement: nothing refuses the deploy, nothing to repair.
        (imported_redis("redis:8.2", None, None, &["/data"]), "/data"),
        // No volume, or more than one: the requirement cannot be read off a mount.
        (
            imported_redis("redis:8.2", None, Some("/bitnami"), &[]),
            "/data",
        ),
        (
            imported_redis("redis:8.2", None, Some("/bitnami"), &["/data", "/backup"]),
            "/data",
        ),
    ];
    for (current, mount_path) in &cases {
        let result = diff(current, &declared_redis("redis:8.2", mount_path));
        assert!(
            result.changes.is_empty(),
            "{}: {:?}",
            current.resources[0],
            result.changes
        );
    }
}

#[test]
fn plan_does_not_move_a_database_volume_or_change_its_image_family() {
    // Open product decision, pinned as it stands: the plan never moves the
    // volume of a database that already runs, and never swaps a Bitnami-layout
    // Redis for the stock image. Neither change carries the data along.
    let declared = declared_redis("redis:8.2", "/data");
    let stock_at_bitnami = imported_redis("redis:8.2", None, Some("/bitnami"), &["/bitnami"]);
    assert!(diff(&stock_at_bitnami, &declared).changes.is_empty());
    let mirror_at_bitnami = imported_redis(
        "railwayapp/redis:8.2",
        None,
        Some("/bitnami"),
        &["/bitnami"],
    );
    assert!(diff(&mirror_at_bitnami, &declared).changes.is_empty());
    let mirror_at_data = imported_redis(
        "railwayapp/redis:8.2",
        Some(REDIS_TEMPLATE_START),
        None,
        &["/data"],
    );
    assert!(diff(&mirror_at_data, &declared).changes.is_empty());
}

#[test]
fn stale_mount_requirement_joins_the_database_region_move() {
    let current = imported_redis("redis:8.2", None, Some("/bitnami"), &["/data"]);
    let mut node = redis("Redis");
    node["image"] = json!("redis:8.2");
    node["source"] = image("redis:8.2");
    node["defaultMountPath"] = json!("/data");
    node["deploy"] =
        json!({ "multiRegionConfig": { "europe-west4-drams3a": { "numReplicas": 1 } } });
    let result = diff(&current, &graph_from(vec![node]));
    // One deploy update: Backboard keeps only the last one per service.
    assert_eq!(kinds(&result), vec!["resource.update"]);
    let change = &result.changes[0];
    assert_eq!(change["field"], "deploy");
    assert_eq!(change["severity"], "destructive");
    assert_eq!(
        change["after"],
        json!({
            "multiRegionConfig": { "europe-west4-drams3a": { "numReplicas": 1 } },
            "requiredMountPath": "/data"
        })
    );
    assert_eq!(change["before"]["requiredMountPath"], "/bitnami");
}

#[test]
fn healthy_template_databases_of_every_engine_plan_nothing() {
    let engines = [
        (
            "postgres",
            "ghcr.io/railwayapp-templates/postgres-ssl:18",
            "/var/lib/postgresql/data",
        ),
        ("mysql", "mysql:9", "/var/lib/mysql"),
        ("mongo", "mongo:8", "/data/db"),
    ];
    for (engine, image_name, mount_path) in engines {
        for required in [Some(mount_path), None] {
            let mut deploy =
                json!({ "multiRegionConfig": { "us-east4-eqdc4a": { "numReplicas": 1 } } });
            if let Some(required) = required {
                deploy["requiredMountPath"] = json!(required);
            }
            let current = environment_config_to_graph(
                &json!({
                    "services": {
                        "db-id": {
                            "source": { "image": image_name },
                            "deploy": deploy,
                            "volumeMounts": { "vol-id": { "mountPath": mount_path } }
                        }
                    },
                    "volumes": { "vol-id": { "sizeMB": 5000, "region": "us-east4-eqdc4a" } }
                }),
                &EnvironmentConfigToGraphOptions {
                    project_name: Some("app".into()),
                    service_names_by_id: super::compiler::map_from_str(&[("db-id", "db")]),
                    volume_names_by_id: super::compiler::map_from_str(&[("vol-id", "db-volume")]),
                    template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl")]),
                    ..Default::default()
                },
            );
            let mut node = redis("db");
            node["engine"] = json!(engine);
            node["image"] = json!(image_name);
            node["source"] = image(image_name);
            node["defaultMountPath"] = json!(mount_path);
            let result = diff(&current, &graph_from(vec![node]));
            assert!(
                result.changes.is_empty() && result.diagnostics.is_empty(),
                "{engine}: {:?} {:?}",
                result.changes,
                result.diagnostics
            );
        }
    }
}

#[test]
fn inline_volume_config_is_hoisted() {
    let graph = project_definition_to_graph(&json!({
        "name": "app",
        "resources": [service("web", json!({
            "volumeAttachments": {
                "data": {
                    "volume": "volume.data",
                    "mountPath": "/data",
                    "volumeConfig": { "sizeMB": 4096, "region": "europe-west4" }
                }
            }
        }))]
    }));
    let vol = graph
        .resources
        .iter()
        .find(|r| r["address"] == "volume.data")
        .unwrap();
    assert_eq!(
        vol["config"],
        json!({ "sizeMB": 4096, "region": "europe-west4" })
    );
    assert!(
        !serde_json::to_string(&graph)
            .unwrap()
            .contains("volumeConfig")
    );
}

/// A template Postgres whose volume carries the three alerts Railway sets.
fn imported_postgres_with_volume_alerts() -> super::graph::RailwayGraph {
    environment_config_to_graph(
        &json!({
            "services": {
                "db-id": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": { "requiredMountPath": "/var/lib/postgresql/data" },
                    "volumeMounts": { "vol-1": { "mountPath": "/var/lib/postgresql/data" } }
                }
            },
            "volumes": {
                "vol-1": {
                    "sizeMB": 50000,
                    "region": "us-west2",
                    "alerts": { "usage": { "80": {}, "95": {}, "100": {} } }
                }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("db-id", "db")]),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-1", "db-volume")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl-postgres")]),
            ..Default::default()
        },
    )
}

#[test]
fn database_volume_alerts_are_read_and_converge() {
    let current = imported_postgres_with_volume_alerts();
    let db = current
        .resources
        .iter()
        .find(|resource| resource["type"] == "database")
        .unwrap();
    assert_eq!(
        db["volume"]["alerts"],
        json!({ "usage": { "80": {}, "95": {}, "100": {} } })
    );

    let authored = |alerts: Value| {
        let mut node = postgres("db", None);
        node["volume"] = json!({ "alerts": alerts });
        graph_from(vec![node])
    };
    // The alerts that are live, written in the file: nothing to do.
    let same = authored(json!({ "usage": { "80": {}, "95": {}, "100": {} } }));
    assert!(diff(&current, &same).changes.is_empty());

    // One more threshold: that threshold alone is planned.
    let more = authored(json!({ "usage": { "80": {}, "90": {}, "95": {}, "100": {} } }));
    let change_set = diff(&current, &more);
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    assert_eq!(change_set.changes[0]["field"], "volume");
    assert_eq!(
        change_set.changes[0]["details"],
        json!(["volume.alerts.usage.90 (null → {})"])
    );

    // One threshold fewer: Railway merges the block, so the one the file no
    // longer lists is sent as null.
    let fewer = authored(json!({ "usage": { "80": {}, "95": {} } }));
    let change_set = diff(&current, &fewer);
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    assert_eq!(
        change_set.changes[0]["details"],
        json!(["volume.alerts.usage.100 ({} → null)"])
    );
    assert_eq!(
        change_set.changes[0]["after"]["alerts"]["usage"],
        json!({ "80": {}, "95": {}, "100": null })
    );
}

#[test]
fn platform_volume_alerts_do_not_churn() {
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "web": {
                    "source": { "image": "ghcr.io/acme/api:1.2.3" },
                    "volumeMounts": { "vol-1": { "mountPath": "/data" } }
                }
            },
            "volumes": {
                "vol-1": {
                    "sizeMB": 1024,
                    "region": "us-west2",
                    "alerts": { "usage": { "80": {}, "95": {}, "100": {} } },
                    "allowOnlineResize": true
                }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-1", "data")]),
            ..Default::default()
        },
    );
    let desired = project_definition_to_graph(&json!({
        "name": "app",
        "resources": [service("web", json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "volumeAttachments": {
                "data": {
                    "volume": "volume.data",
                    "mountPath": "/data",
                    "volumeConfig": { "sizeMB": 1024, "region": "us-west2" }
                }
            }
        }))]
    }));
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn authored_database_start_command_still_diffs() {
    let node = |start: &str| {
        let mut db = postgres("db", None);
        db["deploy"] = json!({ "startCommand": start });
        graph_from(vec![db])
    };
    assert_eq!(
        diff(&node("old-start"), &node("new-start")).changes[0]["field"],
        "deploy"
    );
}

/// A Postgres HA node as Railway reports it: the template's image and its
/// restart policy, neither of which a pulled file states.
fn imported_ha_node(deploy_extra: Value) -> super::graph::RailwayGraph {
    let mut deploy = json!({
        "multiRegionConfig": { "us-east4-eqdc4a": { "numReplicas": 1 } },
        "requiredMountPath": "/var/lib/postgresql/data",
        "restartPolicyType": "ALWAYS"
    });
    for (key, value) in deploy_extra.as_object().into_iter().flatten() {
        deploy[key] = value.clone();
    }
    environment_config_to_graph(
        &json!({
            "services": {
                "db-id": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": deploy,
                    "volumeMounts": { "vol-id": { "mountPath": "/var/lib/postgresql/data" } }
                }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[("db-id", "Postgres-1")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db-id", "tpl-postgres")]),
            ..Default::default()
        },
    )
}

#[test]
fn a_database_deploy_field_the_file_does_not_state_stays_as_it_runs() {
    let current = imported_ha_node(json!({}));
    // The file pull writes: a deploy block with the region and nothing else.
    let pulled = graph_from(vec![postgres("Postgres-1", Some("us-east4-eqdc4a"))]);
    assert!(diff(&current, &pulled).changes.is_empty());
    // A file with no deploy block at all.
    let bare = graph_from(vec![postgres("Postgres-1", None)]);
    assert!(diff(&current, &bare).changes.is_empty());
}

#[test]
fn a_database_deploy_field_the_file_states_is_planned_alone() {
    let current = imported_ha_node(json!({ "healthcheckPath": "/health" }));
    let mut node = postgres("Postgres-1", Some("us-east4-eqdc4a"));
    node["deploy"]["restartPolicyType"] = json!("NEVER");
    let change_set = diff(&current, &graph_from(vec![node]));
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    let change = &change_set.changes[0];
    assert_eq!(change["field"], "deploy");
    assert_eq!(
        change["details"],
        json!([r#"deploy.restartPolicyType ("ALWAYS" → "NEVER")"#])
    );
    // Backboard clears what `before` has and `after` lacks, so the field the
    // file is silent about must not be in `before`.
    assert!(change["before"].get("healthcheckPath").is_none());
    assert_eq!(change["before"]["restartPolicyType"], "ALWAYS");
}

#[test]
fn a_null_database_deploy_field_is_planned_as_a_clear() {
    let current = imported_ha_node(json!({}));
    let mut node = postgres("Postgres-1", Some("us-east4-eqdc4a"));
    node["deploy"]["restartPolicyType"] = Value::Null;
    let change_set = diff(&current, &graph_from(vec![node]));
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    assert_eq!(
        change_set.changes[0]["details"],
        json!([r#"deploy.restartPolicyType ("ALWAYS" → null)"#])
    );
}

#[test]
fn never_deletes_database_realized_volume() {
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "db": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": { "requiredMountPath": "/var/lib/postgresql/data" },
                    "volumeMounts": { "vol-1": { "mountPath": "/var/lib/postgresql/data" } }
                }
            },
            "volumes": { "vol-1": { "sizeMB": 50000, "region": "us-west2" } }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-1", "postgres-volume")]),
            template_service_ids_by_id: super::compiler::map_from_str(&[("db", "tpl-postgres")]),
            ..Default::default()
        },
    );
    let desired = graph_from(vec![postgres("db", None)]);
    let result = diff(&current, &desired);
    assert!(!kinds(&result).contains(&"resource.delete".to_string()));
}

#[test]
fn warns_instead_of_deleting_mounted_volume() {
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "web": {
                    "source": { "image": "ghcr.io/acme/api:1.2.3" },
                    "volumeMounts": { "vol-1": { "mountPath": "/data" } }
                }
            },
            "volumes": { "vol-1": { "sizeMB": 1024, "region": "us-west2" } }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-1", "data")]),
            ..Default::default()
        },
    );
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/api:1.2.3") }),
    )]);
    let result = diff(&current, &desired);
    assert!(!kinds(&result).contains(&"resource.delete".to_string()));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == "resources.volume.data" && d.message.contains("mounted by"))
    );
}

/// A pulled project: two databases, a service, and each database's volume.
fn database_volume_project() -> super::graph::RailwayGraph {
    environment_config_to_graph(
        &json!({
            "services": {
                "pg-id": {
                    "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                    "deploy": { "requiredMountPath": "/var/lib/postgresql/data" },
                    "volumeMounts": { "vol-pg": { "mountPath": "/var/lib/postgresql/data" } }
                },
                "redis-id": {
                    "source": { "image": "railwayapp/redis:8.2" },
                    "deploy": { "requiredMountPath": "/bitnami" },
                    "volumeMounts": { "vol-redis": { "mountPath": "/bitnami" } }
                },
                "web-id": { "source": { "image": "ghcr.io/acme/api:1.2.3" } }
            },
            "volumes": {
                "vol-pg": { "sizeMB": 50000, "region": "us-west2" },
                "vol-redis": { "sizeMB": 50000, "region": "us-west2" }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[
                ("pg-id", "Postgres"),
                ("redis-id", "Redis"),
                ("web-id", "web"),
            ]),
            volume_names_by_id: super::compiler::map_from_str(&[
                ("vol-pg", "postgres-volume"),
                ("vol-redis", "redis-volume"),
            ]),
            template_service_ids_by_id: super::compiler::map_from_str(&[
                ("pg-id", "tpl-postgres"),
                ("redis-id", "tpl-redis"),
            ]),
            ..Default::default()
        },
    )
}

fn deletes(result: &super::change_set::ChangeSet) -> Vec<String> {
    result
        .changes
        .iter()
        .filter(|change| change["kind"] == "resource.delete")
        .map(|change| change["address"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn removing_a_database_and_its_volume_deletes_both_once() {
    let current = database_volume_project();
    let web = service("web", json!({ "source": image("ghcr.io/acme/api:1.2.3") }));
    let desired = graph_from(vec![
        postgres("Postgres", None),
        web.clone(),
        volume(
            "postgres-volume",
            json!({ "sizeMB": 50000, "region": "us-west2" }),
        ),
    ]);
    let result = diff(&current, &desired);
    assert_eq!(
        deletes(&result),
        vec!["database.Redis", "volume.redis-volume"],
        "{:?}",
        result.changes
    );
    let volume_delete = result
        .changes
        .iter()
        .find(|change| change["address"] == "volume.redis-volume")
        .unwrap();
    assert_eq!(volume_delete["severity"], "destructive");
    assert_eq!(volume_delete["previous"]["type"], "volume");
    assert!(render_change_set(&result).contains("- Delete volume redis-volume"));

    // Same result when the file never declared the volumes separately.
    let result = diff(&current, &graph_from(vec![postgres("Postgres", None), web]));
    assert_eq!(
        deletes(&result),
        vec!["database.Redis", "volume.redis-volume"]
    );
}

#[test]
fn declared_database_owns_its_undeclared_volume() {
    let current = database_volume_project();
    let desired = graph_from(vec![
        postgres("Postgres", None),
        redis("Redis"),
        service("web", json!({ "source": image("ghcr.io/acme/api:1.2.3") })),
    ]);
    let result = diff(&current, &desired);
    assert!(deletes(&result).is_empty(), "{:?}", result.changes);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
}

#[test]
fn volume_declared_without_its_database_is_kept() {
    let current = database_volume_project();
    let desired = graph_from(vec![
        postgres("Postgres", None),
        service("web", json!({ "source": image("ghcr.io/acme/api:1.2.3") })),
        volume(
            "redis-volume",
            json!({ "sizeMB": 50000, "region": "us-west2" }),
        ),
    ]);
    assert_eq!(deletes(&diff(&current, &desired)), vec!["database.Redis"]);
}

#[test]
fn detached_undeclared_volume_is_deleted() {
    let current = environment_config_to_graph(
        &json!({
            "services": { "web": { "source": { "image": "ghcr.io/acme/api:1.2.3" } } },
            "volumes": { "vol-1": { "sizeMB": 50000, "region": "us-west2" } }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            volume_names_by_id: super::compiler::map_from_str(&[("vol-1", "orphan")]),
            ..Default::default()
        },
    );
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/api:1.2.3") }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(deletes(&result), vec!["volume.orphan"]);
    assert_ne!(render_change_set(&result), "No changes.");
    assert!(render_change_set(&result).contains("- Delete volume orphan"));
}

#[test]
fn pull_renders_a_database_volume_only_on_the_database() {
    let graph = super::compiler::without_database_volumes(database_volume_project());
    let addresses: Vec<String> = graph
        .resources
        .iter()
        .map(super::graph::resource_addr)
        .collect();
    assert!(
        !addresses
            .iter()
            .any(|address| address.starts_with("volume."))
    );
    let redis = graph
        .resources
        .iter()
        .find(|resource| resource["address"] == "database.Redis")
        .unwrap();
    assert_eq!(redis["volume"]["sizeMB"], 50000);
}

#[test]
fn warns_instead_of_deleting_undeclared_bucket() {
    let current = environment_config_to_graph(
        &json!({
            "services": { "web": { "source": { "image": "ghcr.io/acme/api:1.2.3" } } },
            "buckets": { "bkt-1": { "region": "sjc" } }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            bucket_names_by_id: super::compiler::map_from_str(&[("bkt-1", "files")]),
            ..Default::default()
        },
    );
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/api:1.2.3") }),
    )]);
    let result = diff(&current, &desired);
    assert!(!kinds(&result).contains(&"resource.delete".to_string()));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == "resources.bucket.files" && d.message.contains("never deleted"))
    );
}

#[test]
fn removing_a_service_is_destructive() {
    let current = env_config(json!({
        "services": {
            "web": { "source": { "repo": "railwayapp/demo" } },
            "api": { "source": { "repo": "railwayapp/api" } }
        }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github("railwayapp/demo") }),
    )]);
    let deletion = diff(&current, &desired)
        .changes
        .into_iter()
        .find(|c| c["kind"] == "resource.delete")
        .unwrap();
    assert_eq!(deletion["address"], "service.api");
    assert_eq!(deletion["severity"], "destructive");
}

#[test]
fn does_not_delete_resources_owned_by_another_partial() {
    let current = env_config(json!({
        "services": {
            "api": { "source": { "repo": "acme/api" } },
            "worker": { "source": { "repo": "acme/worker" } }
        }
    }));
    let desired = graph_from(vec![service(
        "api",
        json!({ "source": github("acme/api") }),
    )]);
    let mut owners = IacPartials::new();
    owners.insert("service.api".into(), "api".into());
    owners.insert("service.worker".into(), "worker".into());
    let result = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: false,
        partial: Some("api"),
        owners: Some(&owners),
    });
    assert!(!kinds(&result).contains(&"resource.delete".to_string()));
    assert_eq!(result.declared, vec!["service.api"]);
}

#[test]
fn errors_when_partial_declares_foreign_resource() {
    let current =
        env_config(json!({ "services": { "api": { "source": { "repo": "acme/api" } } } }));
    let desired = graph_from(vec![service(
        "api",
        json!({ "source": github("acme/api") }),
    )]);
    let mut owners = IacPartials::new();
    owners.insert("service.api".into(), "api".into());
    let result = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: false,
        partial: Some("worker"),
        owners: Some(&owners),
    });
    assert!(result.changes.is_empty());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("already managed by partial \"api\""))
    );
}

#[test]
fn errors_when_nameless_file_meets_named_partials() {
    let current =
        env_config(json!({ "services": { "api": { "source": { "repo": "acme/api" } } } }));
    let desired = graph_from(vec![service(
        "api",
        json!({ "source": github("acme/api") }),
    )]);
    let mut owners = IacPartials::new();
    owners.insert("service.api".into(), "api".into());
    let result = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: false,
        partial: None,
        owners: Some(&owners),
    });
    assert!(result.diagnostics.iter().any(|d| d.path == "partial"));
}

#[test]
fn whole_project_owner_still_deletes() {
    let current = env_config(json!({
        "services": {
            "web": { "source": { "repo": "railwayapp/demo" } },
            "api": { "source": { "repo": "railwayapp/api" } }
        }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github("railwayapp/demo") }),
    )]);
    let mut owners = IacPartials::new();
    owners.insert("service.web".into(), "*".into());
    owners.insert("service.api".into(), "*".into());
    let result = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: false,
        partial: None,
        owners: Some(&owners),
    });
    assert!(
        result
            .changes
            .iter()
            .any(|c| c["address"] == "service.api" && c["kind"] == "resource.delete")
    );
}

#[test]
fn deletes_a_partials_own_omitted_service() {
    let current = env_config(json!({
        "services": {
            "api": { "source": { "repo": "acme/api" } },
            "extra": { "source": { "repo": "acme/extra" } }
        }
    }));
    let desired = graph_from(vec![service(
        "api",
        json!({ "source": github("acme/api") }),
    )]);
    let mut owners = IacPartials::new();
    owners.insert("service.api".into(), "api".into());
    owners.insert("service.extra".into(), "api".into());
    let result = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: false,
        partial: Some("api"),
        owners: Some(&owners),
    });
    assert!(
        result
            .changes
            .iter()
            .any(|c| c["address"] == "service.extra" && c["kind"] == "resource.delete")
    );
}

#[test]
fn variable_removal_is_destructive() {
    let current = env_config(json!({
        "services": { "web": { "source": { "repo": "r" }, "variables": { "OLD": { "value": "1" } } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": github("r"),
            "variables": { "NEW": { "type": "literal", "value": "2" } }
        }),
    )]);
    let changes = diff(&current, &desired).changes;
    assert!(changes.iter().any(|c| c["kind"] == "variable.delete"
        && c["variable"] == "OLD"
        && c["severity"] == "destructive"));
    assert!(
        changes.iter().any(|c| c["kind"] == "variable.set"
            && c["variable"] == "NEW"
            && c["severity"] == "safe")
    );
}

#[test]
fn imported_variables_preserve_sealed_and_inline_decrypted() {
    let graph = env_config(json!({
        "services": {
            "web": {
                "source": { "repo": "r" },
                "variables": {
                    "PUBLIC_URL": { "value": "https://example.com", "isSealed": false },
                    "SECRET": { "value": "should-not-leak", "isSealed": true },
                    "MASKED": { "value": "" }
                }
            }
        }
    }));
    let vars = graph
        .resources
        .iter()
        .find(|r| r["name"] == "web")
        .and_then(|r| r.get("variables"))
        .cloned()
        .unwrap();
    assert_eq!(vars["PUBLIC_URL"]["type"], "literal");
    assert_eq!(vars["PUBLIC_URL"]["value"], "https://example.com");
    assert_eq!(vars["SECRET"]["type"], "preserve");
    assert_eq!(vars["MASKED"]["type"], "preserve");
}

#[test]
fn preserve_variable_never_plans() {
    let current = env_config(json!({
        "services": { "web": { "source": { "repo": "r" }, "variables": { "SECRET": { "value": "existing" } } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": github("r"),
            "variables": { "SECRET": { "type": "preserve" } }
        }),
    )]);
    assert!(
        diff(&current, &desired)
            .changes
            .iter()
            .all(|c| { !c["kind"].as_str().unwrap_or("").starts_with("variable") })
    );
}

fn graph_with_policy(resources: Vec<Value>, policy: Value) -> super::graph::RailwayGraph {
    project_definition_to_graph(&json!({
        "name": "app",
        "variables": policy,
        "resources": resources,
    }))
}

fn variable_ops(change_set: &super::change_set::ChangeSet) -> Vec<String> {
    change_set
        .changes
        .iter()
        .filter(|change| {
            change["kind"]
                .as_str()
                .unwrap_or("")
                .starts_with("variable")
        })
        .map(|change| {
            format!(
                "{} {}:{}",
                change["kind"].as_str().unwrap_or(""),
                change["address"].as_str().unwrap_or(""),
                change["variable"].as_str().unwrap_or("")
            )
        })
        .collect()
}

#[test]
fn ignore_patterns_are_removed_from_both_sides_before_diff() {
    let current = env_config(json!({
        "services": {
            "web": { "source": { "repo": "r" }, "variables": {
                "DOPPLER_TOKEN": { "value": "a" },
                "doppler_token": { "value": "case" },
                "NOT_DOPPLER_TOKEN": { "value": "full" },
                "ONLY_API": { "value": "web" },
                "KEEP": { "value": "1" }
            }},
            "api": { "source": { "repo": "r" }, "variables": {
                "DOPPLER_TOKEN": { "value": "b" },
                "ONLY_API": { "value": "api" }
            }}
        }
    }));
    let desired = project_definition_to_graph(&super::eval::normalize_project(json!({
        "name": "app",
        "variables": { "managed": true, "ignore": ["DOPPLER_*", "api/ONLY_*"] },
        "resources": [
            service("web", json!({
                "source": github("r"),
                "env": {
                    "KEEP": { "type": "literal", "value": "1" },
                    "DOPPLER_NEW": { "type": "literal", "value": "nope" },
                    "PUBLIC": "on"
                }
            })),
            service("api", json!({ "source": github("r"), "variables": {} })),
        ]
    })));
    assert!(!desired.variables.default);
    assert_eq!(
        desired.variables.ignore,
        vec!["DOPPLER_*".to_string(), "api/ONLY_*".to_string()]
    );
    let ops = variable_ops(&diff(&current, &desired));
    assert!(
        !ops.iter()
            .any(|op| { op.ends_with(":DOPPLER_TOKEN") || op.ends_with(":DOPPLER_NEW") })
    );
    assert!(
        !ops.iter()
            .any(|op| op == "variable.delete service.api:ONLY_API")
    );
    assert!(
        ops.iter()
            .any(|op| op == "variable.delete service.web:ONLY_API")
    );
    assert!(
        ops.iter()
            .any(|op| op == "variable.delete service.web:doppler_token")
    );
    assert!(
        ops.iter()
            .any(|op| op == "variable.delete service.web:NOT_DOPPLER_TOKEN")
    );
    assert!(ops.iter().any(|op| op == "variable.set service.web:PUBLIC"));
    assert!(!ops.iter().any(|op| op.contains("KEEP")));
}

#[test]
fn unmanaged_variables_plan_no_sets_or_deletes() {
    let current = env_config(json!({
        "services": {
            "web": { "source": { "repo": "r" }, "variables": { "A": { "value": "1" }, "B": { "value": "2" } } },
            "quiet": { "source": { "repo": "r" }, "variables": { "C": { "value": "3" } } }
        }
    }));
    let desired = graph_with_policy(
        vec![
            service(
                "web",
                json!({
                    "source": github("r"),
                    "variables": {
                        "A": { "type": "literal", "value": "changed" },
                        "NEW": { "type": "literal", "value": "x" }
                    }
                }),
            ),
            service("quiet", json!({ "source": github("r") })),
        ],
        json!({ "managed": false, "ignore": [] }),
    );
    let result = diff(&current, &desired);
    assert!(variable_ops(&result).is_empty());
    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == "error")
        .collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].path, "resources.service.web.variables");
    assert_eq!(
        errors[0].message,
        "Variables are unmanaged (project variables.managed is false). Remove env from web or set managed: true."
    );
}

#[test]
fn omitted_env_errors_instead_of_deleting_explicit_empty_stays_authoritative() {
    let current = managed_db_config(json!({
        "services": {
            "web": { "source": { "repo": "r" }, "variables": { "B": { "value": "2" }, "A": { "value": "1" } } },
            "api": { "source": { "repo": "r" }, "variables": { "OLD": { "value": "1" }, "KEEP": { "value": "1" } } },
            "quiet": { "source": { "repo": "r" }, "variables": { "DOPPLER_TOKEN": { "value": "x" } } },
            "pg": {
                "source": { "image": "ghcr.io/railwayapp-templates/postgres-ssl:18" },
                "variables": { "POSTGRES_PASSWORD": { "value": "s" }, "CUSTOM": { "value": "x" } }
            }
        }
    }));
    let pg = current
        .resources
        .iter()
        .find(|resource| resource["name"] == "pg")
        .unwrap();
    assert!(pg.get("variables").is_none());
    let desired = graph_with_policy(
        vec![
            service("web", json!({ "source": github("r") })),
            service("api", json!({ "source": github("r"), "env": {} })),
            service("quiet", json!({ "source": github("r") })),
            postgres("pg", None),
        ],
        json!({ "managed": true, "ignore": ["DOPPLER_*"] }),
    );
    let result = diff(&current, &desired);
    let ops = variable_ops(&result);
    assert!(ops.iter().any(|op| op == "variable.delete service.api:OLD"));
    assert!(
        ops.iter()
            .any(|op| op == "variable.delete service.api:KEEP")
    );
    assert!(ops.iter().all(|op| !op.contains("service.web")));
    assert!(ops.iter().all(|op| !op.contains("service.quiet")));
    assert!(ops.iter().all(|op| !op.contains("pg")));
    let web = result
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.path == "resources.service.web.variables")
        .unwrap();
    assert_eq!(web.severity, "error");
    assert_eq!(
        web.message,
        "web declares no env but Railway has 2 variables (A, B). Declare them, mark them preserve(), or add them to variables.ignore."
    );
    assert!(
        result
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.path != "resources.service.quiet.variables")
    );
    assert!(
        result
            .diagnostics
            .iter()
            .all(|diagnostic| !diagnostic.path.contains("database.pg"))
    );
}

#[test]
fn declared_ignored_key_is_an_error_and_not_set() {
    let current = env_config(json!({ "services": { "web": { "source": { "repo": "r" } } } }));
    let desired = graph_with_policy(
        vec![service(
            "web",
            json!({
                "source": github("r"),
                "variables": {
                    "DOPPLER_TOKEN": { "type": "literal", "value": "x" },
                    "SECRET": { "type": "literal", "value": "y" },
                    "OK": { "type": "literal", "value": "z" }
                }
            }),
        )],
        json!({ "managed": true, "ignore": ["DOPPLER_*", "web/SECRET"] }),
    );
    let result = diff(&current, &desired);
    let ops = variable_ops(&result);
    assert!(
        ops.iter()
            .all(|op| !op.contains("DOPPLER") && !op.contains("SECRET"))
    );
    assert!(ops.iter().any(|op| op == "variable.set service.web:OK"));
    let messages: Vec<_> = result
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert!(messages.contains(&"web.DOPPLER_TOKEN is declared and also ignored by \"DOPPLER_*\"."));
    assert!(messages.contains(&"web.SECRET is declared and also ignored by \"web/SECRET\"."));
}

#[test]
fn malformed_ignore_patterns_error() {
    let current = env_config(json!({ "services": { "web": { "source": { "repo": "r" } } } }));
    let desired = graph_with_policy(
        vec![service(
            "web",
            json!({ "source": github("r"), "variables": {} }),
        )],
        json!({ "managed": true, "ignore": ["", "a/b/c", "web/", "ghost/*"] }),
    );
    let errors: Vec<_> = diff(&current, &desired)
        .diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == "error")
        .map(|diagnostic| diagnostic.message)
        .collect();
    assert!(
        errors
            .iter()
            .any(|message| message == "variables.ignore contains an empty pattern.")
    );
    assert!(
        errors
            .iter()
            .any(|message| message.contains("a/b/c") && message.contains("more than one"))
    );
    assert!(
        errors
            .iter()
            .any(|message| message.contains("web/") && message.contains("empty key"))
    );
    assert!(errors.iter().any(|message| {
        message.contains("ghost") && message.contains("neither in the file nor on Railway")
    }));
}

#[test]
fn unused_ignore_pattern_warns() {
    let current = env_config(json!({
        "services": { "web": { "source": { "repo": "r" }, "variables": {
            "KEEP": { "value": "1" },
            "OTHER": { "value": "1" }
        } } }
    }));
    let desired = graph_with_policy(
        vec![service(
            "web",
            json!({
                "source": github("r"),
                "variables": { "OTHER": { "type": "preserve" } }
            }),
        )],
        json!({ "managed": true, "ignore": ["UNUSED_*", "KEEP"] }),
    );
    let result = diff(&current, &desired);
    let warnings: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == "warning")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].message,
        "variables.ignore pattern \"UNUSED_*\" matches no variable."
    );
    assert!(
        result
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != "error")
    );
    assert!(variable_ops(&result).is_empty());
}

#[test]
fn variable_policy_report_and_header_line() {
    let bare = graph_from(vec![service("web", json!({}))]);
    assert!(bare.variables.default && bare.variables.managed && bare.variables.ignore.is_empty());
    let current = env_config(json!({
        "services": {
            "web": { "source": { "repo": "r" }, "variables": {
                "DOPPLER_A": { "value": "1" },
                "DOPPLER_B": { "value": "2" },
                "OTHER": { "value": "3" }
            }},
            "metabase": { "source": { "repo": "r" }, "variables": {
                "MB_DB": { "value": "1" },
                "SITE": { "value": "1" }
            }}
        }
    }));
    let default_report = super::change_set::variable_policy_report(&current, &bare);
    assert_eq!(
        super::graph::format_variable_policy_line(&default_report, 5),
        "variables: managed (default)"
    );

    let desired = graph_with_policy(
        vec![
            service(
                "web",
                json!({
                    "source": github("r"),
                    "variables": { "OTHER": { "type": "preserve" } }
                }),
            ),
            service(
                "metabase",
                json!({
                    "source": github("r"),
                    "variables": {
                        "MB_DB": { "type": "preserve" },
                        "SITE": { "type": "preserve" }
                    }
                }),
            ),
        ],
        json!({ "managed": true, "ignore": ["DOPPLER_*", "metabase/*"] }),
    );
    let report = super::change_set::variable_policy_report(&current, &desired);
    assert!(!report.default);
    assert_eq!(report.ignored_count, 4);
    assert_eq!(report.by_pattern["DOPPLER_*"], 2);
    assert_eq!(report.by_pattern["metabase/*"], 2);
    assert_eq!(
        super::graph::format_variable_policy_line(&report, 5),
        "variables: managed \u{00b7} 4 ignored on Railway (DOPPLER_* 2, metabase/* 2)"
    );
    let value = serde_json::to_value(&report).unwrap();
    let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "byPattern".to_string(),
            "default".to_string(),
            "ignore".to_string(),
            "ignoredCount".to_string(),
            "managed".to_string(),
        ]
    );

    let explicit = graph_with_policy(
        vec![service("web", json!({ "source": github("r") }))],
        json!({ "managed": true, "ignore": [] }),
    );
    assert_eq!(
        super::graph::format_variable_policy_line(
            &super::change_set::variable_policy_report(&current, &explicit),
            5
        ),
        "variables: managed"
    );

    let unmanaged = graph_with_policy(
        vec![service("web", json!({ "source": github("r") }))],
        json!({ "managed": false }),
    );
    assert_eq!(
        super::graph::format_variable_policy_line(
            &super::change_set::variable_policy_report(&current, &unmanaged),
            5
        ),
        "variables: unmanaged \u{00b7} 5 on Railway not managed"
    );
}

#[test]
fn redacts_variable_values_in_plan_output() {
    let secret = "sk-super-secret-value-123";
    let current = env_config(json!({ "services": { "web": { "source": { "repo": "r" } } } }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": github("r"),
            "variables": { "API_KEY": { "type": "literal", "value": secret } }
        }),
    )]);
    let change_set = diff(&current, &desired);
    let change = change_set
        .changes
        .iter()
        .find(|c| c["variable"] == "API_KEY")
        .unwrap();
    let rendered = format!(
        "{}{:?}{:?}",
        render_change_set(&change_set),
        change.get("summary"),
        change.get("details")
    );
    assert!(!rendered.contains(secret));
    assert!(rendered.contains("«hidden»"));
    assert_eq!(change["after"]["value"], secret);
}

#[test]
fn reveal_values_prints_secrets() {
    let secret = "sk-super-secret-value-123";
    let current = env_config(json!({ "services": { "web": { "source": { "repo": "r" } } } }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": github("r"),
            "variables": { "API_KEY": { "type": "literal", "value": secret } }
        }),
    )]);
    let change_set = diff_graphs(DiffOptions {
        current: &current,
        desired: &desired,
        reveal_values: true,
        partial: None,
        owners: None,
    });
    let details = change_set.changes[0]["details"][0].as_str().unwrap();
    assert!(details.contains(secret));
    assert!(!details.contains("«hidden»"));
}

#[test]
fn registry_credentials_first_apply_plans_and_redacts() {
    let password = "hunter2-secret";
    let current = env_config(
        json!({ "services": { "web": { "source": { "image": "ghcr.io/acme/api:1.2.3" } } } }),
    );
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "deploy": { "registryCredentials": { "username": "robot", "password": password } }
        }),
    )]);
    let changes = diff(&current, &desired).changes;
    assert_eq!(changes[0]["field"], "deploy");
    assert!(!format!("{:?}", changes[0]["details"]).contains(password));
}

#[test]
fn masked_registry_credentials_do_not_churn() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": { "username": "*****", "password": "*****" } }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "deploy": { "registryCredentials": { "username": "robot", "password": "hunter2-secret" } }
        }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn null_registry_credentials_do_not_churn() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": null }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "deploy": { "registryCredentials": { "username": "robot", "password": "hunter2-secret" } }
        }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn omitting_credentials_does_not_plan_removal() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": { "username": "*****", "password": "*****" } }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/api:1.2.3") }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn decrypted_credential_rotation_plans_without_leaking() {
    let password = "hunter2-secret";
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": { "username": "robot", "password": "old-password" } }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "deploy": { "registryCredentials": { "username": "robot", "password": password } }
        }),
    )]);
    let changes = diff(&current, &desired).changes;
    let rendered = format!(
        "{:?}{:?}",
        changes[0].get("summary"),
        changes[0].get("details")
    );
    assert!(rendered.contains("registryCredentials"));
    assert!(!rendered.contains(password));
    assert!(!rendered.contains("old-password"));
}

#[test]
fn rotate_one_field_when_remote_is_masked() {
    let password = "hunter2-secret";
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": { "username": "*****", "password": "*****" } }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/api:1.2.3"),
            "deploy": { "registryCredentials": { "username": "*****", "password": password } }
        }),
    )]);
    assert_eq!(
        diff(&current, &desired).changes[0]["after"],
        json!({ "registryCredentials": { "password": password } })
    );
}

#[test]
fn image_to_github_clears_credentials() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": "ghcr.io/acme/api:1.2.3" },
            "deploy": { "registryCredentials": { "username": "*****", "password": "*****" } }
        } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github("railwayapp/api") }),
    )]);
    let changes = diff(&current, &desired).changes;
    assert!(changes.iter().any(|c| c["field"] == "source"));
    assert!(changes
        .iter()
        .any(|c| c["field"] == "deploy" && c["after"] == json!({ "registryCredentials": null })));
}

#[test]
fn stale_auto_updates_on_github_source_do_not_drift() {
    let current = env_config(json!({
        "services": { "web": { "source": { "repo": "acme/api", "branch": "main", "autoUpdates": { "type": "patch", "schedule": [] } } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github("acme/api") }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn refuses_repo_config_owned_service() {
    let current = env_config(json!({
        "services": { "web": { "source": { "repo": "r" }, "configFile": "railway.json" } }
    }));
    let desired = graph_from(vec![service("web", json!({ "source": github("r") }))]);
    let result = diff(&current, &desired);
    assert!(result.changes.is_empty());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("railway.json"))
    );
}

#[test]
fn restores_volume_group_membership() {
    let graph = environment_config_to_graph(
        &json!({
            "groups": { "group-id": { "name": "Storage" } },
            "volumes": { "volume-id": { "region": "us-west2", "sizeMB": 1024 } }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            volume_names_by_id: super::compiler::map_from_str(&[("volume-id", "data")]),
            volume_group_ids_by_id: super::compiler::map_from_str(&[("volume-id", "group-id")]),
            ..Default::default()
        },
    );
    assert!(
        graph
            .resources
            .iter()
            .any(|r| r["address"] == "volume.data" && r["groupId"] == "Storage")
    );
}

#[test]
fn omits_unreferenced_canvas_groups() {
    let graph = env_config(json!({
        "groups": {
            "production": { "name": "Production" },
            "test": { "name": "Test-only Sandbox" }
        },
        "services": { "web": { "source": { "image": "nginx:latest" }, "groupId": "production" } }
    }));
    assert!(
        graph
            .resources
            .iter()
            .any(|r| r["address"] == "group.Production")
    );
    assert!(
        !graph
            .resources
            .iter()
            .any(|r| r["address"] == "group.Test-only Sandbox")
    );
}

#[test]
fn bucket_creation_requires_region() {
    let current = graph_from(vec![]);
    for resource in [
        json!({ "type": "bucket", "name": "assets" }),
        json!({ "type": "bucket", "name": "assets", "config": {} }),
        json!({ "type": "bucket", "name": "assets", "config": { "region": null } }),
    ] {
        let desired = graph_from(vec![resource]);
        let result = diff(&current, &desired);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == "error"
                    && diagnostic.path == "resources.bucket.assets.config.region"
                    && diagnostic.message.contains("missing a region")
            }),
            "expected a missing-region diagnostic, got {:?}",
            result.diagnostics
        );
    }
}

#[test]
fn bucket_creation_rejects_invalid_regions() {
    let current = graph_from(vec![]);
    for region in [
        json!(""),
        json!("auto"),
        json!("us-east4-eqdc4a"),
        json!("IAD"),
        json!(" iad "),
        json!(42),
        json!(false),
        json!([]),
        json!({ "region": "iad" }),
    ] {
        let desired = graph_from(vec![json!({
            "type": "bucket", "name": "assets", "config": { "region": region }
        })]);
        let result = diff(&current, &desired);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == "error"
                    && diagnostic.path == "resources.bucket.assets.config.region"
                    && diagnostic.message.contains("sjc, iad, ams, sin")
            }),
            "expected an invalid-region diagnostic for {region}, got {:?}",
            result.diagnostics
        );
    }
}

#[test]
fn bucket_creation_accepts_storage_regions() {
    let current = graph_from(vec![]);
    for region in ["sjc", "iad", "ams", "sin"] {
        let desired = graph_from(vec![bucket("assets", region)]);
        let result = diff(&current, &desired);
        assert!(result.diagnostics.is_empty(), "region {region}");
        assert_eq!(kinds(&result), ["resource.create"]);
    }
}

#[test]
fn bucket_creation_error_remains_with_a_co_created_service() {
    let current = graph_from(vec![]);
    let desired = graph_from(vec![
        json!({ "type": "bucket", "name": "assets" }),
        service("web", json!({ "source": image("nginx:latest") })),
    ]);
    let result = diff(&current, &desired);
    assert!(result.diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == "error" && diagnostic.path == "resources.bucket.assets.config.region"
    }));
    assert!(result.changes.iter().any(|change| {
        change["kind"] == "resource.create" && change["address"] == "service.web"
    }));
}

#[test]
fn bucket_existing_unchanged_region_does_not_need_create_validation() {
    let current = env_config(json!({ "buckets": { "assets": { "region": "legacy-region" } } }));
    let desired = graph_from(vec![bucket("assets", "legacy-region")]);
    let result = diff(&current, &desired);
    assert!(result.diagnostics.is_empty());
    assert!(result.changes.is_empty());
}

fn bucket_with_config(name: &str, config: Value) -> Value {
    json!({
        "address": format!("bucket.{name}"),
        "type": "bucket",
        "name": name,
        "config": config,
    })
}

#[test]
fn bucket_rules_the_file_does_not_state_are_left_alone() {
    let current = env_config(json!({ "buckets": { "assets": {
        "region": "sjc",
        "corsRules": [{ "origins": ["https://app.example"], "methods": ["GET"], "maxAgeSeconds": 3600 }],
        "expiryRules": [{ "prefix": "tmp/", "days": 7 }],
    } } }));
    for config in [
        json!({ "region": "sjc" }),
        json!({ "region": "sjc", "corsRules": null, "expiryRules": null }),
    ] {
        let desired = graph_from(vec![bucket_with_config("assets", config)]);
        let result = diff(&current, &desired);
        assert!(result.diagnostics.is_empty());
        assert!(result.changes.is_empty(), "{:?}", result.changes);
    }
}

#[test]
fn bucket_rules_equal_to_the_current_ones_plan_nothing() {
    let rules = json!({
        "region": "sjc",
        "corsRules": [{ "origins": ["https://app.example"], "methods": ["GET"], "maxAgeSeconds": 3600 }],
        "expiryRules": [{ "prefix": "tmp/", "days": 7 }],
    });
    let current = env_config(json!({ "buckets": { "assets": rules.clone() } }));
    let desired = graph_from(vec![bucket_with_config("assets", rules)]);
    assert!(diff(&current, &desired).changes.is_empty());
}

#[test]
fn bucket_rules_the_file_changes_or_empties_are_planned() {
    let current = env_config(json!({ "buckets": { "assets": {
        "region": "sjc",
        "corsRules": [{ "origins": ["https://app.example"], "methods": ["GET"], "maxAgeSeconds": 3600 }],
        "expiryRules": [{ "prefix": "tmp/", "days": 7 }],
    } } }));

    // One kind stated: the other is not in the change, so it is left alone.
    let desired = graph_from(vec![bucket_with_config(
        "assets",
        json!({ "region": "sjc", "expiryRules": [{ "prefix": "tmp/", "days": 30 }] }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), ["resource.update"]);
    assert_eq!(result.changes[0]["field"], "config");
    assert_eq!(
        result.changes[0]["after"],
        json!({ "region": "sjc", "expiryRules": [{ "prefix": "tmp/", "days": 30 }] })
    );
    assert_eq!(result.changes[0]["before"].get("corsRules"), None);

    // An empty list is a statement: it removes the rules.
    let desired = graph_from(vec![bucket_with_config(
        "assets",
        json!({ "region": "sjc", "corsRules": [] }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), ["resource.update"]);
    assert_eq!(result.changes[0]["after"]["corsRules"], json!([]));
}

#[test]
fn bucket_rules_stated_for_a_bucket_with_none_are_planned() {
    let current = env_config(json!({ "buckets": { "assets": { "region": "sjc" } } }));
    let desired = graph_from(vec![bucket_with_config(
        "assets",
        json!({ "region": "sjc", "expiryRules": [{ "prefix": "tmp/", "days": 7 }] }),
    )]);
    let result = diff(&current, &desired);
    assert_eq!(kinds(&result), ["resource.update"]);
    assert_eq!(result.changes[0]["field"], "config");
}

#[test]
fn bucket_region_change_is_an_error() {
    let current = env_config(json!({ "buckets": { "assets": { "region": "sjc" } } }));
    let desired = graph_from(vec![bucket("assets", "ams")]);
    assert!(
        diff(&current, &desired)
            .diagnostics
            .iter()
            .any(|d| d.message.contains("region"))
    );
}

#[test]
fn evaluates_typescript_default_export() {
    let dir = tempfile_dir("railway-iac-ts-");
    let file = dir.join("railway.ts");
    std::fs::write(
        &file,
        r#"
export const partial = "api";
export default () => ({
  name: "app",
  resources: [{ address: "service.api", type: "service", name: "api" }],
});
"#,
    )
    .unwrap();
    let evaluated = evaluate_file(&file).expect("node should evaluate railway.ts");
    assert_eq!(evaluated.partial.as_deref(), Some("api"));
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["address"] == "service.api")
    );
}

#[test]
fn evaluates_python_partial_and_graph() {
    if which::which("python3").is_err() {
        return;
    }
    let dir = tempfile_dir("railway-iac-py-");
    let file = dir.join("railway.py");
    std::fs::write(
        &file,
        r#"
PARTIAL = "api"
def main(ctx=None):
    return {"name": "app", "resources": [{"type": "service", "name": "api", "start": "echo api"}]}
"#,
    )
    .unwrap();
    let evaluated = evaluate_file(&file).expect("python3 should evaluate railway.py");
    assert_eq!(evaluated.partial.as_deref(), Some("api"));
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["address"] == "service.api")
    );
}

#[test]
fn evaluates_go_partial_and_graph() {
    if which::which("go").is_err() {
        return;
    }
    let dir = tempfile_dir("railway-iac-go-");
    let file = dir.join("railway.go");
    std::fs::write(dir.join("go.mod"), "module railway-eval\n\ngo 1.22\n").unwrap();
    std::fs::write(
        &file,
        r#"
package main

const Partial = "api"

type graph map[string]any

func (g graph) Graph() map[string]any { return g }

func Railway() graph {
	return graph{
		"name": "app",
		"resources": []any{
			map[string]any{"type": "service", "name": "api", "start": "echo api"},
		},
	}
}
"#,
    )
    .unwrap();
    let evaluated = evaluate_file(&file).expect("go should evaluate railway.go");
    assert_eq!(evaluated.partial.as_deref(), Some("api"));
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["address"] == "service.api")
    );
}

fn eval_context_production() -> EvalContext {
    EvalContext {
        command: Some("plan".into()),
        project_id: Some("proj_123".into()),
        project_name: Some("acme".into()),
        environment_id: Some("env_123".into()),
        environment: Some("production".into()),
        environment_name: Some("production".into()),
        pr: None,
    }
}

fn eval_context_pr() -> EvalContext {
    EvalContext {
        environment: Some("railway-cli-pr-123".into()),
        environment_name: Some("railway-cli-pr-123".into()),
        pr: Some(PrContext {
            number: 123,
            branch: Some("feat/x".into()),
            base: Some("dev".into()),
            base_unavailable: false,
        }),
        ..eval_context_production()
    }
}

#[test]
fn evaluates_typescript_with_cli_context() {
    let dir = tempfile_dir("railway-iac-ts-ctx-");
    let file = dir.join("railway.ts");
    std::fs::write(
        &file,
        r#"
export default (ctx) => ({
  name: "app",
  resources: [{
    address: "service.api",
    type: "service",
    name: ctx.isEnvironment("production") ? "prod-api" : "dev-api",
  }],
});
"#,
    )
    .unwrap();
    let evaluated = evaluate_file_with_context(&file, &eval_context_production())
        .expect("node should evaluate railway.ts with context");
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["name"] == "prod-api")
    );
}

#[test]
fn evaluates_python_with_cli_context() {
    if which::which("python3").is_err() {
        return;
    }
    let dir = tempfile_dir("railway-iac-py-ctx-");
    let file = dir.join("railway.py");
    std::fs::write(
        &file,
        r#"
def main(ctx=None):
    name = "prod-api" if ctx.is_environment("production") else "dev-api"
    return {"name": "app", "resources": [{"type": "service", "name": name, "start": "echo api"}]}
"#,
    )
    .unwrap();
    let evaluated = evaluate_file_with_context(&file, &eval_context_production())
        .expect("python3 should evaluate railway.py with context");
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["name"] == "prod-api")
    );
}

#[test]
fn evaluates_go_with_cli_context() {
    if which::which("go").is_err() {
        return;
    }
    let dir = tempfile_dir("railway-iac-go-ctx-");
    let file = dir.join("railway.go");
    std::fs::write(dir.join("go.mod"), "module railway-eval\n\ngo 1.22\n").unwrap();
    std::fs::write(
        &file,
        r#"
package main

type graph map[string]any

func (g graph) Graph() map[string]any { return g }

type evalCtx struct {
	Environment     string
	EnvironmentName string
}

func Railway(ctx evalCtx) graph {
	name := "dev-api"
	if ctx.Environment == "production" {
		name = "prod-api"
	}
	return graph{
		"name": "app",
		"resources": []any{
			map[string]any{"type": "service", "name": name, "start": "echo api"},
		},
	}
}
"#,
    )
    .unwrap();
    let evaluated = evaluate_file_with_context(&file, &eval_context_production())
        .expect("go should evaluate railway.go with context");
    assert!(
        evaluated
            .graph
            .resources
            .iter()
            .any(|r| r["name"] == "prod-api")
    );
}

#[test]
fn eval_context_pr_environment_json() {
    let value = eval_context_pr().to_json();
    assert_eq!(
        value["pr"],
        json!({
            "number": 123,
            "branch": "feat/x",
            "base": "dev"
        })
    );
    assert!(value.get("ephemeral").is_none());
    assert!(value.get("baseEnvironment").is_none());
}

#[test]
fn eval_context_non_pr_environment_json() {
    let value = eval_context_production().to_json();
    assert!(value["pr"].is_null());
    assert!(value.get("ephemeral").is_none());
    assert!(value.get("baseEnvironment").is_none());
}

#[test]
fn evaluates_typescript_branching_on_pr_context() {
    let dir = tempfile_dir("railway-iac-ts-pr-");
    let file = dir.join("railway.ts");
    std::fs::write(
        &file,
        r#"
export default (ctx) => ({
  name: "app",
  resources: [{
    address: "service.api",
    type: "service",
    name: ctx.pr ? `${ctx.pr.base}:${ctx.pr.number}:${ctx.pr.branch}` : "no-pr",
  }],
});
"#,
    )
    .unwrap();
    let with_pr = evaluate_file_with_context(&file, &eval_context_pr())
        .expect("node should evaluate railway.ts with ctx.pr");
    assert!(
        with_pr
            .graph
            .resources
            .iter()
            .any(|r| r["name"] == "dev:123:feat/x")
    );
    let without_pr = evaluate_file_with_context(&file, &eval_context_production())
        .expect("node should evaluate railway.ts without ctx.pr");
    assert!(
        without_pr
            .graph
            .resources
            .iter()
            .any(|r| r["name"] == "no-pr")
    );
}

#[test]
fn eval_context_advertises_iac_features() {
    let value = eval_context_production().to_json();
    assert_eq!(value["features"], json!(IAC_FEATURES));
    assert_eq!(
        value["features"],
        json!([
            "variables-policy",
            "environments",
            "pr-context",
            "environment-owned-branch"
        ])
    );
}

#[test]
fn the_plan_stops_on_deploy_values_the_apply_refuses() {
    let refused = |deploy: Value| {
        refused_deploy_value_diagnostics(&graph_from(vec![service(
            "api",
            json!({ "deploy": deploy }),
        )]))
        .into_iter()
        .map(|diagnostic| {
            assert_eq!(diagnostic.severity, "error");
            diagnostic.path
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(
        refused(json!({ "preDeployCommand": ["npm run migrate", "npm run seed"] })),
        ["resources.service.api.preDeploy"]
    );
    assert_eq!(
        refused(json!({ "numReplicas": 0 })),
        ["resources.service.api.replicas"]
    );
    assert_eq!(
        refused(json!({ "multiRegionConfig": {
            "us-west2": { "numReplicas": 0 },
            "europe-west4-drams3a": { "numReplicas": 2 }
        } })),
        ["resources.service.api.replicas.us-west2"]
    );
    assert!(
        refused(json!({
            "preDeployCommand": ["npm run migrate && npm run seed"],
            "numReplicas": 1,
            "multiRegionConfig": { "us-west2": { "numReplicas": 1 }, "europe-west4-drams3a": {} }
        }))
        .is_empty()
    );
}

#[test]
fn unknown_project_key_is_an_error() {
    let diagnostics = unknown_field_diagnostics(&json!({
        "name": "app",
        "notAField": true,
        "resources": []
    }));
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].severity, "error");
    assert_eq!(diagnostics[0].path, "project.notAField");
    assert_eq!(
        diagnostics[0].message,
        format!(
            "Unknown field \"notAField\" on project. This CLI (v{}) does not support it; upgrade the Railway CLI.",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn unknown_resource_key_is_an_error() {
    let diagnostics = unknown_field_diagnostics(&json!({
        "name": "app",
        "resources": [{
            "address": "service.web",
            "type": "service",
            "name": "web",
            "notAField": true
        }]
    }));
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].severity, "error");
    assert_eq!(diagnostics[0].path, "resources.service.web.notAField");
    assert_eq!(
        diagnostics[0].message,
        format!(
            "Unknown field \"notAField\" on service.web. This CLI (v{}) does not support it; upgrade the Railway CLI.",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn accepts_every_known_project_and_resource_key() {
    let mut project = serde_json::Map::new();
    for key in IAC_PROJECT_FIELDS {
        project.insert((*key).to_string(), json!({}));
    }
    let mut resource = serde_json::Map::new();
    for key in IAC_RESOURCE_FIELDS {
        resource.insert((*key).to_string(), json!({}));
    }
    resource.insert("address".into(), json!("service.web"));
    resource.insert("type".into(), json!("service"));
    resource.insert("name".into(), json!("web"));
    project.insert("resources".into(), json!([Value::Object(resource)]));
    let diagnostics = unknown_field_diagnostics(&Value::Object(project));
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    let fixtures = json!({
        "name": "app",
        "environments": ["production"],
        "variables": { "managed": false },
        "resources": [
            service("web", json!({
                "source": github("acme/web"),
                "start": "npm start",
                "build": "npm run build",
                "variables": { "PORT": { "type": "literal", "value": "8080" } },
                "volumeAttachments": {
                    "data": {
                        "volume": "volume.data",
                        "mountPath": "/data",
                        "volumeConfig": { "sizeMB": 1024 }
                    }
                }
            })),
            postgres("db", Some("us-west2")),
            volume("data", json!({ "sizeMB": 1024, "region": "us-west2" })),
            bucket("assets", "sjc"),
            {
                "address": "group.api",
                "type": "group",
                "name": "api",
                "color": "blue",
                "icon": "box",
                "isCollapsed": false
            }
        ]
    });
    let diagnostics = unknown_field_diagnostics(&fixtures);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

fn tempfile_dir(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn legacy_runner_only_when_explicitly_requested() {
    assert!(!super::use_legacy_ts_runner(None));
    assert!(super::use_legacy_ts_runner(Some("railway-iac-ts")));
}

fn github_source(repo: &str, branch: Option<&str>, root: Option<&str>) -> Value {
    let mut source = json!({ "type": "github", "repo": repo });
    if let Some(branch) = branch {
        source["branch"] = json!(branch);
    }
    if let Some(root) = root {
        source["rootDirectory"] = json!(root);
    }
    source
}

fn follow_with<'a>(
    in_pr_environment: bool,
    pr_branch: Option<&'a str>,
    pr_repo: Option<&'a str>,
    defaults: &'a std::collections::BTreeMap<String, String>,
) -> super::change_set::BranchFollow<'a> {
    super::change_set::BranchFollow {
        in_pr_environment,
        pr_branch,
        pr_repo,
        default_branches: defaults,
    }
}

fn diff_following(
    current: &super::graph::RailwayGraph,
    desired: &super::graph::RailwayGraph,
    follow: &super::change_set::BranchFollow<'_>,
) -> super::change_set::ChangeSet {
    super::change_set::diff_graphs_following(
        DiffOptions {
            current,
            desired,
            reveal_values: false,
            partial: None,
            owners: None,
        },
        Some(follow),
    )
}

#[test]
fn branchless_desired_source_does_not_change_a_remote_branch() {
    let current = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("develop"), None) }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", None, None) }),
    )]);
    assert!(diff(&current, &desired).changes.is_empty());
}

const PINNED_IMAGE: &str =
    "ghcr.io/acme/api@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn omitted_service_source_does_not_clear_a_remote_image() {
    let current = env_config(json!({
        "services": { "web": { "source": { "image": PINNED_IMAGE } } }
    }));
    let desired = graph_from(vec![service("web", json!({}))]);
    let changes = diff(&current, &desired).changes;
    assert!(
        !changes.iter().any(|change| change["field"] == "source"),
        "{changes:#?}"
    );
}

#[test]
fn omitted_service_source_keeps_registry_credentials() {
    let current = env_config(json!({
        "services": { "web": {
            "source": { "image": PINNED_IMAGE },
            "deploy": { "registryCredentials": { "username": "*****", "password": "*****" } }
        } }
    }));
    let desired = graph_from(vec![service("web", json!({}))]);
    let changes = diff(&current, &desired).changes;
    assert!(changes.is_empty(), "{changes:#?}");
}

#[test]
fn declared_service_image_change_is_still_planned() {
    let current = env_config(json!({
        "services": { "web": { "source": { "image": PINNED_IMAGE } } }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": image("ghcr.io/acme/api:2") }),
    )]);
    let change = diff(&current, &desired)
        .changes
        .into_iter()
        .find(|change| change["field"] == "source")
        .unwrap();
    assert_eq!(change["after"]["image"], "ghcr.io/acme/api:2");
}

#[test]
fn branchless_source_change_omits_the_branch_key() {
    let current = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("develop"), Some("web")) }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", None, Some("api")) }),
    )]);
    let change = diff(&current, &desired)
        .changes
        .into_iter()
        .find(|change| change["field"] == "source")
        .unwrap();
    assert!(change["after"].get("branch").is_none());
    assert!(!change["after"].to_string().contains("branch"));
    assert_eq!(change["after"]["rootDirectory"], "api");
}

#[test]
fn new_branchless_service_plans_the_repo_default_branch() {
    let defaults = std::collections::BTreeMap::from([("acme/api".into(), "main".into())]);
    let follow = follow_with(false, None, None, &defaults);
    let current = graph_from(vec![]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", None, None) }),
    )]);
    let change_set = diff_following(&current, &desired, &follow);
    assert!(change_set.diagnostics.is_empty());
    let create = &change_set.changes[0];
    assert_eq!(create["kind"], "resource.create");
    assert_eq!(create["resource"]["source"]["branch"], "main");
    assert_eq!(create["details"][0], "branch: main (repo default)");
    assert_eq!(
        create["summary"],
        "Create service web (branch: main (repo default))"
    );
}

#[test]
fn new_branchless_service_in_a_pr_environment_uses_the_pr_branch() {
    let defaults = std::collections::BTreeMap::from([
        ("acme/api".into(), "main".into()),
        ("other/lib".into(), "trunk".into()),
    ]);
    let follow = follow_with(true, Some("feat/login"), Some("Acme/API"), &defaults);
    let current = graph_from(vec![]);
    let desired = graph_from(vec![
        service(
            "web",
            json!({ "source": github_source("acme/api", None, None) }),
        ),
        service(
            "lib",
            json!({ "source": github_source("other/lib", None, None) }),
        ),
    ]);
    let change_set = diff_following(&current, &desired, &follow);
    assert!(change_set.diagnostics.is_empty());
    let web = change_set
        .changes
        .iter()
        .find(|change| change["address"] == "service.web")
        .unwrap();
    let lib = change_set
        .changes
        .iter()
        .find(|change| change["address"] == "service.lib")
        .unwrap();
    assert_eq!(web["resource"]["source"]["branch"], "feat/login");
    assert_eq!(web["details"][0], "branch: feat/login (PR branch)");
    assert_eq!(
        web["summary"],
        "Create service web (branch: feat/login (PR branch))"
    );
    assert_eq!(lib["resource"]["source"]["branch"], "trunk");
    assert_eq!(lib["details"][0], "branch: trunk (repo default)");
}

#[test]
fn new_branchless_service_errors_when_the_default_branch_is_unknown() {
    let defaults = std::collections::BTreeMap::new();
    let follow = follow_with(false, None, None, &defaults);
    let current = graph_from(vec![]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", None, None) }),
    )]);
    let change_set = diff_following(&current, &desired, &follow);
    assert!(change_set.changes.is_empty());
    assert_eq!(
        change_set.diagnostics[0].message,
        "web is new and its github() source has no branch. Set branch for the first deploy; it can be removed afterwards."
    );
}

#[test]
fn pr_environment_rejects_a_pin_that_differs_from_the_deployed_branch() {
    let defaults = std::collections::BTreeMap::new();
    let follow = follow_with(true, Some("feat/login"), Some("acme/api"), &defaults);
    let current = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("feat/login"), None) }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("main"), None) }),
    )]);
    let change_set = diff_following(&current, &desired, &follow);
    assert_eq!(
        change_set.diagnostics[0].message,
        "web pins branch \"main\" but this PR environment deploys \"feat/login\". Remove branch to follow the environment."
    );
}

#[test]
fn pr_environment_allows_another_repo_to_change_branch() {
    let defaults = std::collections::BTreeMap::new();
    let follow = follow_with(true, Some("feat/login"), Some("acme/api"), &defaults);
    let current = graph_from(vec![service(
        "lib",
        json!({ "source": github_source("other/lib", Some("main"), None) }),
    )]);
    let desired = graph_from(vec![service(
        "lib",
        json!({ "source": github_source("other/lib", Some("develop"), None) }),
    )]);
    let change_set = diff_following(&current, &desired, &follow);
    assert!(change_set.diagnostics.is_empty());
    assert!(
        change_set
            .changes
            .iter()
            .any(|change| change["field"] == "source")
    );
}

#[test]
fn pr_environment_allows_a_pin_matching_the_deployed_branch() {
    let defaults = std::collections::BTreeMap::new();
    let follow = follow_with(true, Some("feat/login"), Some("acme/api"), &defaults);
    let current = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("feat/login"), None) }),
    )]);
    let desired = graph_from(vec![service(
        "web",
        json!({ "source": github_source("acme/api", Some("feat/login"), None) }),
    )]);
    let change_set = diff_following(&current, &desired, &follow);
    assert!(change_set.diagnostics.is_empty());
    assert!(change_set.changes.is_empty());
}

fn function_service(name: &str, code: &str) -> Value {
    service(
        name,
        json!({
            "source": image("ghcr.io/railwayapp/function:1.4.0"),
            "deploy": { "startCommand": super::functions::encode_function_code(code) },
        }),
    )
}

#[test]
fn live_function_image_services_are_kind_function() {
    let graph = environment_config_to_graph(
        &json!({
            "services": {
                "hello": {
                    "source": { "image": "ghcr.io/railwayapp/function-bun:1.4.0" },
                    "deploy": { "startCommand": super::functions::encode_function_code("export default {}\n") }
                },
                "api": { "source": { "image": "ghcr.io/acme/api:1" } }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            ..Default::default()
        },
    );
    let kind_of = |name: &str| {
        graph
            .resources
            .iter()
            .find(|resource| resource["name"] == name)
            .and_then(|resource| resource["kind"].as_str().map(str::to_string))
    };
    assert_eq!(kind_of("hello").as_deref(), Some("function"));
    assert_eq!(kind_of("api").as_deref(), Some("docker-image"));
}

#[test]
fn function_code_changes_plan_a_source_diff_instead_of_base64() {
    let current = graph_from(vec![function_service(
        "hello",
        "const a = 1;\nconst b = 2;\n",
    )]);
    let mut desired_node = function_service("hello", "const a = 1;\nconst b = 3;\n");
    desired_node["kind"] = json!("function");
    let desired = graph_from(vec![desired_node]);

    let result = diff(&current, &desired);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert_eq!(result.changes.len(), 1);
    let change = &result.changes[0];
    assert_eq!(change["field"], "deploy");
    assert_eq!(change["summary"], "Update hello source code");
    let details: Vec<&str> = change["details"]
        .as_array()
        .unwrap()
        .iter()
        .map(|detail| detail.as_str().unwrap())
        .collect();
    assert_eq!(
        details,
        vec![
            "source code (+1 -1)",
            "  const a = 1;",
            "- const b = 2;",
            "+ const b = 3;"
        ]
    );
    assert!(!serde_json::to_string(&details).unwrap().contains("run.sh"));
}

#[test]
fn dropping_a_function_start_command_warns_and_reports_the_removal() {
    let current = graph_from(vec![function_service("hello", "line 1\nline 2\n")]);
    let mut without_code = service(
        "hello",
        json!({ "source": image("ghcr.io/railwayapp/function:1.4.0") }),
    );
    without_code["kind"] = json!("function");
    let desired = graph_from(vec![without_code]);

    let result = diff(&current, &desired);
    assert_eq!(result.changes.len(), 1);
    assert_eq!(result.changes[0]["summary"], "Update hello source code");
    assert_eq!(
        result.changes[0]["details"],
        json!(["source code (2 lines, removed)"])
    );
    assert_eq!(result.diagnostics.len(), 1);
    let warning = &result.diagnostics[0];
    assert_eq!(warning.severity, "warning");
    assert_eq!(warning.path, "resources.service.hello.deploy.startCommand");
    assert!(warning.message.contains("declared without code"));
    // The SDK field is `codeFile` (`code_file` in Python), not `code`.
    assert!(
        warning
            .message
            .contains("Pass `codeFile` (`code_file` in Python) to fn()")
    );
    assert!(!warning.message.contains("Pass `code` "));
}

#[test]
fn creating_a_function_reports_its_source_size() {
    let current = graph_from(vec![]);
    let desired = graph_from(vec![function_service("hello", "a\nb\nc\n")]);
    let result = diff(&current, &desired);
    assert_eq!(result.changes[0]["kind"], "resource.create");
    assert_eq!(
        result.changes[0]["details"],
        json!(["source code (3 lines)"])
    );
}

#[test]
fn unchanged_function_code_with_other_deploy_edits_keeps_plain_details() {
    let mut current_node = function_service("hello", "same\n");
    current_node["deploy"]["healthcheckPath"] = json!("/old");
    let mut desired_node = function_service("hello", "same\n");
    desired_node["deploy"]["healthcheckPath"] = json!("/new");
    let result = diff(
        &graph_from(vec![current_node]),
        &graph_from(vec![desired_node]),
    );
    assert_eq!(result.changes.len(), 1);
    assert_eq!(
        result.changes[0]["details"],
        json!(["deploy.healthcheckPath (\"/old\" → \"/new\")"])
    );
}

#[test]
fn pre_deploy_timeout_round_trips_through_plan_and_apply() {
    // `deploy.preDeployTimeoutSeconds` has no special casing anywhere in the
    // engine: it rides along inside the opaque `deploy` block. Pin that so a
    // future allowlist or normaliser cannot drop it silently.
    let current = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1" },
                "deploy": { "preDeployCommand": ["npm run migrate"] }
            }
        }
    }));
    let desired = graph_from(vec![service(
        "web",
        json!({
            "source": image("ghcr.io/acme/web:1"),
            "deploy": { "preDeployCommand": ["npm run migrate"], "preDeployTimeoutSeconds": 600 }
        }),
    )]);

    let change_set = diff(&current, &desired);
    assert_eq!(kinds(&change_set), vec!["resource.update"]);
    let change = &change_set.changes[0];
    assert_eq!(change["field"], "deploy");
    assert_eq!(change["after"]["preDeployTimeoutSeconds"], json!(600));
    assert_eq!(change["deployEffect"], "deploy");
    let details = change["details"].as_array().unwrap();
    assert_eq!(details.len(), 1);
    assert!(
        details[0]
            .as_str()
            .unwrap()
            .starts_with("deploy.preDeployTimeoutSeconds"),
        "unexpected detail: {}",
        details[0]
    );

    // Converged state plans nothing.
    let converged = env_config(json!({
        "services": {
            "web": {
                "source": { "image": "ghcr.io/acme/web:1" },
                "deploy": { "preDeployCommand": ["npm run migrate"], "preDeployTimeoutSeconds": 600 }
            }
        }
    }));
    assert!(diff(&converged, &desired).changes.is_empty());

    // Compiling the desired graph back to an environment config keeps it too.
    let config = graph_to_environment_config(&desired, &CompileOptions::default());
    assert_eq!(
        config["services"]["web"]["deploy"]["preDeployTimeoutSeconds"],
        json!(600)
    );
}

#[test]
fn reference_tag_quotes_names_like_the_dashboard() {
    use super::graph::reference_tag;
    assert_eq!(reference_tag("Redis", "REDIS_URL"), "${{Redis.REDIS_URL}}");
    assert_eq!(
        reference_tag("Bree -  Redis", "REDIS_URL"),
        "${{\"Bree -  Redis\".REDIS_URL}}"
    );
    assert_eq!(reference_tag("api.v2", "PORT"), "${{\"api.v2\".PORT}}");
}

#[test]
fn typed_reference_to_a_spaced_name_matches_the_stored_quoted_reference() {
    let current = env_config(json!({
        "services": {
            "App Database": {},
            "Main App": { "variables": {
                "DATABASE_URL": { "value": "${{\"App Database\".DATABASE_URL}}" }
            } }
        }
    }));
    let desired = graph_from(vec![
        service("App Database", json!({})),
        service(
            "Main App",
            json!({ "variables": { "DATABASE_URL": {
                "type": "reference",
                "resource": "service.App Database",
                "output": "DATABASE_URL"
            } } }),
        ),
    ]);
    let changes = diff(&current, &desired).changes;
    assert!(
        !changes
            .iter()
            .any(|change| change["kind"] == "variable.set"),
        "{changes:#?}"
    );
}

/// Plan the way the engine does: diff against live, then add overrides for staged entries.
fn plan_with_staged(
    live: &Value,
    staged: &Value,
    desired: &super::graph::RailwayGraph,
) -> super::change_set::ChangeSet {
    let options = EnvironmentConfigToGraphOptions {
        project_name: Some("app".into()),
        service_names_by_id: super::compiler::map_from_str(&[("worker-id", "worker")]),
        ..Default::default()
    };
    let current = environment_config_to_graph(live, &options);
    let staged_graph =
        environment_config_to_graph(&super::compiler::overlay_staged(live, staged), &options);
    let mut result = diff(&current, desired);
    let overrides = super::change_set::staged_overrides(
        &diff(&staged_graph, desired),
        &super::compiler::staged_entries(staged, &options.service_names_by_id),
        &current,
    );
    super::change_set::add_staged_overrides(&mut result.changes, &overrides);
    result
}

fn live_worker() -> Value {
    json!({
        "services": {
            "worker-id": {
                "source": { "image": "ghcr.io/acme/worker:1" },
                "deploy": { "numReplicas": 1 },
                "variables": { "LOG_LEVEL": { "value": "info" } }
            }
        }
    })
}

fn worker(variables: Value, deploy: Value) -> Value {
    service(
        "worker",
        json!({
            "source": image("ghcr.io/acme/worker:1"),
            "deploy": deploy,
            "variables": variables,
        }),
    )
}

fn info() -> Value {
    json!({ "LOG_LEVEL": { "type": "literal", "value": "info" } })
}

#[test]
fn plan_replaces_a_stale_staged_variable_the_file_reverted() {
    let staged = json!({
        "services": { "worker-id": { "variables": { "LOG_LEVEL": { "value": "debug" } } } }
    });
    let desired = graph_from(vec![worker(
        info(),
        json!({ "numReplicas": 2, "restartPolicyMaxRetries": 5 }),
    )]);
    let result = plan_with_staged(&live_worker(), &staged, &desired);
    let log_level = result
        .changes
        .iter()
        .find(|change| change["variable"] == "LOG_LEVEL")
        .expect("staged LOG_LEVEL must be planned");
    assert_eq!(log_level["kind"], "variable.set");
    assert_eq!(log_level["after"]["value"], "info");
    assert_eq!(log_level["before"]["value"], "debug");
    let rendered = render_change_set(&result);
    assert!(
        rendered.contains("~ Update variable worker.LOG_LEVEL (replaces staged change)"),
        "{rendered}"
    );
    assert!(
        result
            .changes
            .iter()
            .any(|change| change["field"] == "deploy"),
        "{rendered}"
    );
}

#[test]
fn staged_change_matching_the_file_needs_no_override() {
    let staged = json!({
        "services": { "worker-id": { "variables": { "LOG_LEVEL": { "value": "debug" } } } }
    });
    let desired = graph_from(vec![worker(
        json!({ "LOG_LEVEL": { "type": "literal", "value": "debug" } }),
        json!({ "numReplicas": 1 }),
    )]);
    let result = plan_with_staged(&live_worker(), &staged, &desired);
    assert!(
        !render_change_set(&result).contains("staged"),
        "{:?}",
        result.changes
    );
}

#[test]
fn staged_entries_the_file_does_not_own_are_left_alone() {
    let staged = json!({
        "services": { "worker-id": { "variables": { "LOG_LEVEL": { "value": "debug" } } } }
    });
    let desired = graph_from(vec![worker(
        json!({ "LOG_LEVEL": { "type": "preserve" } }),
        json!({ "numReplicas": 1 }),
    )]);
    let result = plan_with_staged(&live_worker(), &staged, &desired);
    assert!(result.changes.is_empty(), "{:?}", result.changes);
}

#[test]
fn staged_variable_missing_from_the_file_is_dropped_safely() {
    let staged = json!({
        "services": { "worker-id": { "variables": { "DEBUG_SQL": { "value": "1" } } } }
    });
    let desired = graph_from(vec![worker(info(), json!({ "numReplicas": 1 }))]);
    let result = plan_with_staged(&live_worker(), &staged, &desired);
    let dropped = result
        .changes
        .iter()
        .find(|change| change["variable"] == "DEBUG_SQL")
        .expect("staged-only variable must be planned");
    assert_eq!(dropped["kind"], "variable.delete");
    assert_eq!(dropped["severity"], "safe");
    assert_eq!(dropped["summary"], "Drop staged variable worker.DEBUG_SQL");
}

#[test]
fn staged_overlay_removes_null_entries() {
    let merged = super::compiler::overlay_staged(
        &live_worker(),
        &json!({ "services": { "worker-id": { "variables": { "LOG_LEVEL": null } } } }),
    );
    assert!(
        merged["services"]["worker-id"]["variables"]
            .get("LOG_LEVEL")
            .is_none()
    );
    assert_eq!(merged["services"]["worker-id"]["deploy"]["numReplicas"], 1);
}

#[test]
fn replicas_with_a_volume_are_refused() {
    let volume = json!({ "address": "volume.og", "type": "volume", "name": "og", "config": { "sizeMB": 5000 } });
    let worker = |replicas: u64| {
        service(
            "worker",
            json!({
                "deploy": { "multiRegionConfig": { "europe-west4": { "numReplicas": replicas } } },
                "volumeAttachments": { "og": { "volume": "volume.og", "mountPath": "/data" } }
            }),
        )
    };
    let current = graph_from(vec![worker(1), volume.clone()]);
    let refused = diff(&current, &graph_from(vec![worker(2), volume.clone()]));
    assert!(refused.diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == "error" && diagnostic.message.contains("2 replicas")
    }));
    let one = diff(&current, &graph_from(vec![worker(1), volume]));
    assert!(
        !one.diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("replicas"))
    );
}

/// A Postgres HA cluster: two Patroni nodes, etcd and the HAProxy edge.
fn postgres_ha_project() -> super::graph::RailwayGraph {
    let patroni = "ghcr.io/railwayapp-templates/postgres-ha/postgres-patroni:18";
    environment_config_to_graph(
        &json!({
            "services": {
                "pg-1": {
                    "source": { "image": patroni },
                    "deploy": { "startCommand": "/patroni.sh" },
                    "clusterRole": "root",
                    "haTemplateCode": "postgres-ha",
                    "volumeMounts": { "vol-1": { "mountPath": "/var/lib/postgresql/data" } }
                },
                "pg-2": {
                    "source": { "image": patroni },
                    "deploy": { "startCommand": "/patroni.sh" },
                    "clusterRole": "replica",
                    "parentServiceId": "pg-1",
                    "volumeMounts": { "vol-2": { "mountPath": "/var/lib/postgresql/data" } }
                },
                "etcd-id": {
                    "source": { "image": "quay.io/coreos/etcd:v3.5" },
                    "clusterRole": "internal",
                    "parentServiceId": "pg-1"
                },
                "proxy-id": {
                    "source": { "image": "haproxy:3.2" },
                    "clusterRole": "edge",
                    "parentServiceId": "pg-1"
                }
            },
            "volumes": {
                "vol-1": { "sizeMB": 50000, "region": "us-west2" },
                "vol-2": { "sizeMB": 50000, "region": "us-west2" }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[
                ("pg-1", "Postgres"),
                ("pg-2", "Postgres-2"),
                ("etcd-id", "etcd-1"),
                ("proxy-id", "Postgres HA"),
            ]),
            volume_names_by_id: super::compiler::map_from_str(&[
                ("vol-1", "postgres-volume"),
                ("vol-2", "postgres-2-volume"),
            ]),
            template_service_ids_by_id: super::compiler::map_from_str(&[
                ("pg-1", "tpl"),
                ("pg-2", "tpl"),
            ]),
            ..Default::default()
        },
    )
}

#[test]
fn file_from_before_ha_conversion_does_not_break_the_cluster() {
    let current = postgres_ha_project();
    // Written for the standalone database: default image, no other members.
    let desired = graph_from(vec![
        postgres("Postgres", None),
        service("Postgres HA", json!({ "source": image("haproxy:3.2") })),
    ]);
    let result = diff(&current, &desired);
    assert!(deletes(&result).is_empty(), "{:?}", result.changes);
    assert!(
        !result
            .changes
            .iter()
            .any(|change| change.to_string().contains("postgres-ssl")),
        "{:?}",
        result.changes
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == "resources.database.Postgres" && d.message.contains("HA cluster")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn pulled_ha_cluster_plans_nothing() {
    let current = postgres_ha_project();
    let result = diff(&current, &current);
    assert!(result.changes.is_empty(), "{:?}", result.changes);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
}

#[test]
fn mongo_ha_root_keeps_its_image_and_start_after_conversion() {
    let mongo_ha = "ghcr.io/railwayapp-templates/mongo-ha/mongo:8.0";
    let current = environment_config_to_graph(
        &json!({
            "services": {
                "m-1": {
                    "source": { "image": mongo_ha },
                    "clusterRole": "root",
                    "haTemplateCode": "mongo-ha",
                    "volumeMounts": { "vol-1": { "mountPath": "/data/db" } }
                },
                "m-2": {
                    "source": { "image": mongo_ha },
                    "clusterRole": "replica",
                    "parentServiceId": "m-1",
                    "volumeMounts": { "vol-2": { "mountPath": "/data/db" } }
                }
            },
            "volumes": {
                "vol-1": { "sizeMB": 5000, "region": "us-west2" },
                "vol-2": { "sizeMB": 5000, "region": "us-west2" }
            }
        }),
        &EnvironmentConfigToGraphOptions {
            project_name: Some("app".into()),
            service_names_by_id: super::compiler::map_from_str(&[
                ("m-1", "mongo"),
                ("m-2", "mongo-2"),
            ]),
            volume_names_by_id: super::compiler::map_from_str(&[
                ("vol-1", "mongo-volume"),
                ("vol-2", "mongo-2-volume"),
            ]),
            template_service_ids_by_id: super::compiler::map_from_str(&[
                ("m-1", "tpl"),
                ("m-2", "tpl"),
            ]),
            ..Default::default()
        },
    );
    // The pre-conversion file: stock image plus a custom start script.
    let mut desired_mongo = json!({
        "address": "database.mongo", "type": "database", "kind": "database",
        "engine": "mongo", "name": "mongo", "image": "mongo:8.0",
        "source": image("mongo:8.0"),
        "deploy": { "startCommand": "bash -c ./init.sh" },
    });
    desired_mongo["defaultMountPath"] = json!("/data/db");
    let result = diff(&current, &graph_from(vec![desired_mongo]));
    assert!(result.changes.is_empty(), "{:?}", result.changes);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.message.contains("image and start command")),
        "{:?}",
        result.diagnostics
    );
}

#[test]
fn omitted_start_command_does_not_clear_an_ha_members() {
    let current = postgres_ha_project();
    let result = diff(&current, &graph_from(vec![postgres("Postgres", None)]));
    assert!(
        !result
            .changes
            .iter()
            .any(|c| c.to_string().contains("startCommand")),
        "{:?}",
        result.changes
    );
}
