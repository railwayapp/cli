use serde_json::{Map, Value, json};

use crate::controllers::database_engines::parse_image_ref;

use super::change_set::Diagnostic;
use super::graph::{
    Edge, EnvironmentNode, ProjectNode, RAILWAY_GRAPH_VERSION, RailwayGraph, VariablePolicy,
    resource_addr, resource_address, resource_name, resource_type,
};
use super::json::{field, field_str, prune_empty};

/// Top-level project keys `project_definition_to_graph` reads, plus `variables`.
pub const IAC_PROJECT_FIELDS: &[&str] = &[
    "name",
    "id",
    "resources",
    "services",
    "Resources",
    "environments",
    "variables",
];

/// Top-level resource keys the compiler reads, plus `environments`.
/// `kind` and `start` are read while normalizing; `output` is written onto
/// database nodes and emitted by the SDKs.
pub const IAC_RESOURCE_FIELDS: &[&str] = &[
    "address",
    "type",
    "name",
    "kind",
    "start",
    "source",
    "build",
    "deploy",
    "networking",
    "variables",
    "volumeAttachments",
    "volumeMounts",
    "config",
    "configFile",
    "parentServiceId",
    "groupId",
    "clusterRole",
    "replicaConfig",
    "clusterDisplay",
    "tracing",
    "cdn",
    "engine",
    "image",
    "env",
    "output",
    "defaultMountPath",
    "volume",
    "color",
    "icon",
    "isCollapsed",
    "environments",
];

#[derive(Debug, Clone, Default)]
pub struct CompileOptions {
    pub service_ids_by_name: Map<String, Value>,
    pub existing_service_ids: Vec<String>,
    pub volume_ids_by_service_name: Map<String, Value>,
    pub volume_ids_by_name: Map<String, Value>,
    pub bucket_ids_by_name: Map<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub struct EnvironmentConfigToGraphOptions {
    pub project_name: Option<String>,
    pub service_names_by_id: Map<String, Value>,
    pub volume_names_by_id: Map<String, Value>,
    pub volume_group_ids_by_id: Map<String, Value>,
    pub bucket_names_by_id: Map<String, Value>,
    pub bucket_group_ids_by_id: Map<String, Value>,
    pub custom_domains_by_service_id: Map<String, Value>,
    /// Railway-managed databases are deployed from the official database
    /// templates, so a service carries a `templateServiceId` iff it came from a
    /// template. This is the only provenance the API exposes; without it a
    /// `redis:7` image is just a service.
    pub template_service_ids_by_id: Map<String, Value>,
}

pub fn project_definition_to_graph(definition: &Value) -> RailwayGraph {
    let mut resources = flatten_resources(
        definition
            .get("resources")
            .or_else(|| definition.get("services")),
    );
    for resource in &mut resources {
        normalize_resource_env(resource);
    }
    let mut seen: std::collections::HashSet<String> = resources.iter().map(resource_addr).collect();

    for resource in resources.clone() {
        if !matches!(resource_type(&resource), "service" | "database") {
            continue;
        }
        if resource_type(&resource) == "database" {
            continue;
        }
        let Some(attachments) = field(&resource, "volumeAttachments").and_then(Value::as_object)
        else {
            continue;
        };
        for attachment in attachments.values() {
            let Some(volume) = field_str(attachment, "volume") else {
                continue;
            };
            if seen.contains(volume) {
                continue;
            }
            let volume_name = volume.split('.').skip(1).collect::<Vec<_>>().join(".");
            let mut node = json!({
                "address": volume,
                "type": "volume",
                "name": volume_name,
            });
            if let Some(config) = attachment.get("volumeConfig") {
                node["config"] = config.clone();
            }
            seen.insert(volume.to_string());
            resources.push(node);
        }
    }

    let mut edges = Vec::new();
    for resource in &resources {
        if !matches!(resource_type(resource), "service" | "database") {
            continue;
        }
        let from = resource_addr(resource);
        if resource_type(resource) != "database" {
            if let Some(attachments) =
                field(resource, "volumeAttachments").and_then(Value::as_object)
            {
                for attachment in attachments.values() {
                    if let (Some(volume), Some(mount)) = (
                        field_str(attachment, "volume"),
                        field_str(attachment, "mountPath"),
                    ) {
                        edges.push(Edge {
                            from: from.clone(),
                            to: volume.to_string(),
                            kind: "mount".to_string(),
                            key: Some(mount.to_string()),
                        });
                    }
                }
            }
        }
        if let Some(variables) = field(resource, "variables").and_then(Value::as_object) {
            for (key, value) in variables {
                if field_str(value, "type") == Some("reference") {
                    if let Some(target) = field_str(value, "resource") {
                        edges.push(Edge {
                            from: from.clone(),
                            to: target.to_string(),
                            kind: "variable".to_string(),
                            key: Some(key.clone()),
                        });
                    }
                }
            }
        }
    }

    let resources = resources
        .into_iter()
        .map(strip_runtime_helpers)
        .map(drop_attachment_volume_config)
        .collect();

    RailwayGraph {
        version: RAILWAY_GRAPH_VERSION,
        project: ProjectNode {
            name: field_str(definition, "name")
                .unwrap_or("imported-project")
                .to_string(),
            id: field_str(definition, "id")
                .filter(|id| !id.is_empty())
                .map(str::to_string),
        },
        variables: variable_policy(definition),
        environments: definition
            .get("environments")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| {
                        name.as_str().map(|name| EnvironmentNode {
                            name: name.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        resources,
        edges,
    }
}

/// Authoring files say `env`; the graph and the diff speak `variables`.
/// A missing key stays missing so an omitted env is not an empty map.
pub(crate) fn normalize_resource_env(resource: &mut Value) {
    let Some(obj) = resource.as_object_mut() else {
        return;
    };
    let Some(env) = obj.remove("env") else {
        return;
    };
    if obj.contains_key("variables") {
        return;
    }
    obj.insert("variables".to_string(), coerce_env_map(env));
}

fn coerce_env_map(value: Value) -> Value {
    let Value::Object(map) = value else {
        return value;
    };
    let mut out = Map::new();
    for (key, value) in map {
        let value = match value {
            Value::String(text) => json!({ "type": "literal", "value": text }),
            other => other,
        };
        out.insert(key, value);
    }
    Value::Object(out)
}

fn variable_policy(definition: &Value) -> VariablePolicy {
    let Some(raw) = definition.get("variables") else {
        return VariablePolicy::default();
    };
    if raw.is_null() {
        return VariablePolicy::default();
    }
    let Some(obj) = raw.as_object() else {
        return VariablePolicy {
            managed: true,
            ignore: Vec::new(),
            default: false,
            error: Some("project.variables must be an object with managed and ignore".into()),
        };
    };
    let managed = match obj.get("managed") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return VariablePolicy {
                managed: true,
                ignore: Vec::new(),
                default: false,
                error: Some("project.variables.managed must be a boolean".into()),
            };
        }
    };
    let ignore = match obj.get("ignore") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut ignore = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(pattern) => ignore.push(pattern.to_string()),
                    None => {
                        return VariablePolicy {
                            managed,
                            ignore: Vec::new(),
                            default: false,
                            error: Some("project.variables.ignore entries must be strings".into()),
                        };
                    }
                }
            }
            ignore
        }
        Some(_) => {
            return VariablePolicy {
                managed,
                ignore: Vec::new(),
                default: false,
                error: Some("project.variables.ignore must be an array of strings".into()),
            };
        }
    };
    VariablePolicy {
        managed,
        ignore,
        default: false,
        error: None,
    }
}

pub fn unknown_field_diagnostics(definition: &Value) -> Vec<Diagnostic> {
    let Some(project) = definition.as_object() else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for key in project.keys() {
        if !IAC_PROJECT_FIELDS.contains(&key.as_str()) {
            diagnostics.push(unknown_field(key, "project"));
        }
    }
    let resources = definition
        .get("resources")
        .or_else(|| definition.get("Resources"))
        .or_else(|| definition.get("services"));
    for resource in flatten_resources(resources) {
        let Some(object) = resource.as_object() else {
            continue;
        };
        let address = resource_addr(&resource);
        for key in object.keys() {
            if !IAC_RESOURCE_FIELDS.contains(&key.as_str()) {
                diagnostics.push(unknown_field(key, &address));
            }
        }
    }
    diagnostics
}

fn unknown_field(key: &str, address: &str) -> Diagnostic {
    let path = if address == "project" {
        format!("project.{key}")
    } else {
        format!("resources.{address}.{key}")
    };
    Diagnostic {
        severity: "error".into(),
        path,
        message: format!(
            "Unknown field \"{key}\" on {address}. This CLI (v{}) does not support it; upgrade the Railway CLI.",
            env!("CARGO_PKG_VERSION")
        ),
    }
}

/// Deploy values the server accepts in a plan and refuses in the apply. The
/// plan stops on them instead, under the name the file gives the field.
pub fn refused_deploy_value_diagnostics(graph: &RailwayGraph) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let below_one = |config: &Value| {
        config
            .get("numReplicas")
            .and_then(Value::as_f64)
            .is_some_and(|replicas| replicas < 1.0)
    };
    for resource in &graph.resources {
        let Some(deploy) = resource.get("deploy") else {
            continue;
        };
        let address = resource_addr(resource);
        let mut refuse = |field: String, message: String| {
            diagnostics.push(Diagnostic {
                severity: "error".into(),
                path: format!("resources.{address}.{field}"),
                message,
            });
        };
        let commands = deploy
            .get("preDeployCommand")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if commands > 1 {
            refuse(
                "preDeploy".into(),
                format!(
                    "{address} has {commands} pre-deploy commands; Railway runs one. Join them into one command, such as \"npm run migrate && npm run seed\". A service deployed from a Dockerfile or an image runs it without a shell: wrap it in sh -c \"...\" there."
                ),
            );
        }
        if below_one(deploy) {
            refuse(
                "replicas".into(),
                format!("{address} has fewer than 1 replica. A service runs at least one."),
            );
        }
        let regions = deploy.get("multiRegionConfig").and_then(Value::as_object);
        for (region, config) in regions.into_iter().flatten() {
            if below_one(config) {
                refuse(
                    format!("replicas.{region}"),
                    format!(
                        "{address} has fewer than 1 replica in {region}. A region the service runs in has at least one; remove the region's line to leave it."
                    ),
                );
            }
        }
    }
    diagnostics
}

fn flatten_resources(value: Option<&Value>) -> Vec<Value> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .flat_map(|item| flatten_resources(Some(item)))
            .collect(),
        other => vec![other.clone()],
    }
}

fn drop_attachment_volume_config(mut resource: Value) -> Value {
    let Some(attachments) = resource
        .get_mut("volumeAttachments")
        .and_then(Value::as_object_mut)
    else {
        return resource;
    };
    for attachment in attachments.values_mut() {
        if let Some(obj) = attachment.as_object_mut() {
            obj.remove("volumeConfig");
        }
    }
    resource
}

fn strip_runtime_helpers(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(strip_runtime_helpers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, child)| (key, strip_runtime_helpers(child)))
                .collect(),
        ),
        other => other,
    }
}

pub fn graph_to_environment_config(graph: &RailwayGraph, options: &CompileOptions) -> Value {
    let mut config = json!({ "services": {} });
    let names_by_id: Map<String, Value> = graph
        .resources
        .iter()
        .map(|resource| (resource_addr(resource), json!(resource_name(resource))))
        .collect();
    let existing: std::collections::HashSet<String> =
        options.existing_service_ids.iter().cloned().collect();

    for resource in &graph.resources {
        match resource_type(resource) {
            "service" | "database" => {
                let name = resource_name(resource);
                let service_key = options
                    .service_ids_by_name
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string();
                let is_new = !existing.contains(&service_key);
                let service = if resource_type(resource) == "database" {
                    let volume_id = options
                        .volume_ids_by_service_name
                        .get(name)
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    database_to_environment_config(resource, is_new, volume_id.as_deref())
                } else {
                    service_to_environment_config(
                        resource,
                        &names_by_id,
                        is_new,
                        &options.volume_ids_by_name,
                    )
                };
                config["services"][service_key.clone()] = service;

                if resource_type(resource) == "database" {
                    if let Some(volume_id) = options
                        .volume_ids_by_service_name
                        .get(name)
                        .and_then(Value::as_str)
                    {
                        let mut volume = json!({ "isCreated": true });
                        if let Some(region) = database_region(resource) {
                            volume["region"] = json!(region);
                        }
                        if let Some(authored) = resource.get("volume").and_then(Value::as_object) {
                            for (key, value) in authored {
                                volume[key] = value.clone();
                            }
                        }
                        config
                            .as_object_mut()
                            .unwrap()
                            .entry("volumes")
                            .or_insert_with(|| json!({}))[volume_id] = volume;
                    }
                }
            }
            "volume" => {
                let volumes = config
                    .as_object_mut()
                    .unwrap()
                    .entry("volumes")
                    .or_insert_with(|| json!({}));
                let existing_id = options
                    .volume_ids_by_name
                    .get(resource_name(resource))
                    .and_then(Value::as_str);
                let key = existing_id.unwrap_or_else(|| resource_name(resource));
                let mut volume = resource.get("config").cloned().unwrap_or_else(|| json!({}));
                if existing_id.is_none() {
                    if let Some(obj) = volume.as_object_mut() {
                        obj.insert("isCreated".to_string(), json!(true));
                    }
                }
                volumes[key] = volume;
            }
            "bucket" => {
                let buckets = config
                    .as_object_mut()
                    .unwrap()
                    .entry("buckets")
                    .or_insert_with(|| json!({}));
                let existing_id = options
                    .bucket_ids_by_name
                    .get(resource_name(resource))
                    .and_then(Value::as_str);
                let key = existing_id.unwrap_or_else(|| resource_name(resource));
                let mut bucket = resource.get("config").cloned().unwrap_or_else(|| json!({}));
                if existing_id.is_none() {
                    if let Some(obj) = bucket.as_object_mut() {
                        obj.insert("isCreated".to_string(), json!(true));
                    }
                }
                if let Some(group_id) = field_str(resource, "groupId") {
                    bucket["groupId"] = json!(group_id);
                }
                buckets[key] = bucket;
            }
            "group" => {
                let groups = config
                    .as_object_mut()
                    .unwrap()
                    .entry("groups")
                    .or_insert_with(|| json!({}));
                groups[resource_name(resource)] = prune_empty(json!({
                    "isCreated": true,
                    "name": resource_name(resource),
                    "color": resource.get("color").cloned().unwrap_or(Value::Null),
                    "icon": resource.get("icon").cloned().unwrap_or(Value::Null),
                    "isCollapsed": resource.get("isCollapsed").cloned().unwrap_or(Value::Null),
                }));
            }
            _ => {}
        }
    }

    prune_empty(config)
}

fn database_region(database: &Value) -> Option<String> {
    let regions = field(database, "deploy")
        .and_then(|deploy| deploy.get("multiRegionConfig"))
        .and_then(Value::as_object)?;
    let present: Vec<_> = regions
        .iter()
        .filter(|(_, config)| !config.is_null())
        .collect();
    if present.len() != 1 {
        return None;
    }
    Some(present[0].0.clone())
}

fn database_deploy(database: &Value, required_mount_path: &str) -> Value {
    let mut deploy = json!({ "requiredMountPath": required_mount_path });
    let Some(source) = field(database, "deploy").and_then(Value::as_object) else {
        return deploy;
    };
    for key in ["multiRegionConfig", "startCommand"] {
        if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
            deploy[key] = value.clone();
        }
    }
    // Null is an explicit clear. Absence means the file is not managing limits.
    if source.contains_key("limitOverride") {
        deploy["limitOverride"] = source.get("limitOverride").cloned().unwrap_or(Value::Null);
    }
    deploy
}

fn database_to_environment_config(
    database: &Value,
    is_new: bool,
    volume_id: Option<&str>,
) -> Value {
    let engine = field_str(database, "engine").unwrap_or("postgres");
    let image = field_str(database, "image").unwrap_or("postgres:16");
    if engine != "postgres" {
        let mut config = json!({
            "source": { "image": image },
        });
        if is_new {
            config["isCreated"] = json!(true);
        }
        if let Some(mount) = field_str(database, "defaultMountPath") {
            config["deploy"] = database_deploy(database, mount);
            if let Some(volume_id) = volume_id {
                config["volumeMounts"] = json!({ volume_id: { "mountPath": mount } });
            }
        }
        return prune_empty(config);
    }

    let mut config = json!({
        "source": { "image": image },
        "deploy": database_deploy(database, "/var/lib/postgresql/data"),
        "variables": {
            "PGDATA": { "value": "/var/lib/postgresql/data/pgdata" },
            "PGHOST": { "value": "${{RAILWAY_PRIVATE_DOMAIN}}" },
            "PGPORT": { "value": "5432" },
            "PGUSER": { "value": "${{POSTGRES_USER}}" },
            "PGDATABASE": { "value": "${{POSTGRES_DB}}" },
            "PGPASSWORD": { "value": "${{POSTGRES_PASSWORD}}" },
            "POSTGRES_DB": { "value": "railway" },
            "DATABASE_URL": { "value": "postgresql://${{PGUSER}}:${{POSTGRES_PASSWORD}}@${{RAILWAY_PRIVATE_DOMAIN}}:5432/${{PGDATABASE}}" },
            "POSTGRES_USER": { "value": "postgres" },
            "SSL_CERT_DAYS": { "value": "820" },
            "POSTGRES_PASSWORD": { "generator": "secret(32, \"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\")" },
            "DATABASE_PUBLIC_URL": { "value": "postgresql://${{PGUSER}}:${{POSTGRES_PASSWORD}}@${{RAILWAY_TCP_PROXY_DOMAIN}}:${{RAILWAY_TCP_PROXY_PORT}}/${{PGDATABASE}}" },
            "RAILWAY_DEPLOYMENT_DRAINING_SECONDS": { "value": "60" },
        },
        "networking": { "tcpProxies": { "5432": {} } },
    });
    if is_new {
        config["isCreated"] = json!(true);
    }
    if let Some(volume_id) = volume_id {
        config["volumeMounts"] = json!({ volume_id: { "mountPath": "/var/lib/postgresql/data" } });
    }
    prune_empty(config)
}

fn service_to_environment_config(
    service: &Value,
    resource_names_by_id: &Map<String, Value>,
    is_new: bool,
    volume_ids_by_name: &Map<String, Value>,
) -> Value {
    let mut config = if is_new {
        json!({ "isCreated": true })
    } else {
        json!({})
    };
    if let Some(source) = field(service, "source") {
        let source_type = field_str(source, "type");
        let mut out = json!({});
        if source_type == Some("github") {
            if let Some(repo) = source.get("repo") {
                out["repo"] = repo.clone();
            }
            if let Some(branch) = source.get("branch") {
                out["branch"] = branch.clone();
            }
        }
        if source_type == Some("image") {
            if let Some(image) = source.get("image") {
                out["image"] = image.clone();
            }
        }
        for key in [
            "rootDirectory",
            "commitSha",
            "upstreamUrl",
            "checkSuites",
            "autoUpdates",
        ] {
            if let Some(value) = source.get(key) {
                out[key] = value.clone();
            }
        }
        let out = prune_empty(out);
        if out.as_object().is_some_and(|obj| !obj.is_empty()) {
            config["source"] = out;
        }
    }
    if let Some(build) = field(service, "build") {
        config["build"] = build.clone();
    }
    if let Some(deploy) = field(service, "deploy") {
        config["deploy"] = deploy.clone();
    }
    if let Some(variables) = field(service, "variables") {
        config["variables"] = variables_to_environment_config(variables, resource_names_by_id);
    }
    if let Some(networking) = field(service, "networking") {
        config["networking"] = networking.clone();
    }
    let mut mounts = Map::new();
    if let Some(attachments) = field(service, "volumeAttachments").and_then(Value::as_object) {
        for attachment in attachments.values() {
            let Some(volume) = field_str(attachment, "volume") else {
                continue;
            };
            let volume_name = resource_names_by_id
                .get(volume)
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| volume.split('.').skip(1).collect::<Vec<_>>().join("."));
            let volume_id = volume_ids_by_name
                .get(&volume_name)
                .and_then(Value::as_str)
                .unwrap_or(&volume_name);
            let mut mount = json!({ "mountPath": attachment.get("mountPath") });
            if let Some(schedules) = attachment.get("backupSchedules") {
                mount["backupSchedules"] = sorted_backup_schedules(schedules);
            }
            mounts.insert(volume_id.to_string(), prune_empty(mount));
        }
    }
    if let Some(existing) = field(service, "volumeMounts").and_then(Value::as_object) {
        for (key, value) in existing {
            mounts.insert(key.clone(), value.clone());
        }
    }
    if !mounts.is_empty() {
        config["volumeMounts"] = Value::Object(mounts);
    }
    for key in [
        "configFile",
        "parentServiceId",
        "groupId",
        "clusterRole",
        "replicaConfig",
        "clusterDisplay",
        "tracing",
        "cdn",
    ] {
        if let Some(value) = field(service, key) {
            config[key] = value.clone();
        }
    }
    prune_empty(config)
}

fn variables_to_environment_config(
    variables: &Value,
    resource_names_by_id: &Map<String, Value>,
) -> Value {
    let Some(map) = variables.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for (key, value) in map {
        if field_str(value, "type") == Some("preserve") {
            continue;
        }
        out.insert(key.clone(), variable_to_config(value, resource_names_by_id));
    }
    Value::Object(out)
}

fn variable_to_config(value: &Value, resource_names_by_id: &Map<String, Value>) -> Value {
    match field_str(value, "type") {
        Some("literal") => {
            let mut copy = value.clone();
            if let Some(obj) = copy.as_object_mut() {
                obj.remove("type");
            }
            copy
        }
        Some("raw") => value.get("value").cloned().unwrap_or(json!({})),
        Some("sharedReference") => {
            let name = field_str(value, "name").unwrap_or("");
            json!({ "value": format!("${{{{shared.{name}}}}}") })
        }
        Some("reference") => {
            let resource = field_str(value, "resource").unwrap_or("");
            let name = resource_names_by_id
                .get(resource)
                .and_then(Value::as_str)
                .unwrap_or(resource);
            let output = field_str(value, "output").unwrap_or("");
            json!({ "value": super::graph::reference_tag(name, output) })
        }
        _ => {
            let mut copy = value.clone();
            if let Some(obj) = copy.as_object_mut() {
                if let Some(generator) = obj
                    .get("generator")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if let Some(token) = obj
                        .get("rotate")
                        .and_then(Value::as_str)
                        .filter(|token| !token.is_empty() && !generator.contains("rotate="))
                    {
                        obj.insert(
                            "generator".to_string(),
                            json!(format!("{generator} rotate={token}")),
                        );
                    }
                    obj.remove("rotate");
                }
            }
            copy
        }
    }
}

/// Railway's HA role for a cluster member (`root`, `replica`, `internal`, `edge`).
/// Import-only: the diff uses it to leave what the cluster owns alone.
fn copy_cluster_role(service: &Value, node: &mut Value) {
    if let Some(role) = field_str(service, "clusterRole") {
        node["clusterRole"] = json!(role);
    }
}

fn database_engine_from_image(image: &str) -> Option<&'static str> {
    let image = parse_image_ref(image)?;
    match image.path.rsplit('/').next()? {
        "postgres" | "postgresql" | "postgres-ssl" | "postgres-patroni" => Some("postgres"),
        "mysql" | "mysql-wrapper" => Some("mysql"),
        "redis" | "redis-sentinel" => Some("redis"),
        "mongo" | "mongodb" => Some("mongo"),
        _ => None,
    }
}

pub fn environment_config_to_graph(
    config: &Value,
    options: &EnvironmentConfigToGraphOptions,
) -> RailwayGraph {
    let mut resources = Vec::new();
    let groups = config
        .get("groups")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let group_names_by_id: Map<String, Value> = groups
        .iter()
        .map(|(id, group)| {
            (
                id.clone(),
                json!(group.get("name").and_then(Value::as_str).unwrap_or(id)),
            )
        })
        .collect();

    let mut database_mounts = Vec::new();
    let mut referenced = std::collections::HashSet::new();
    if let Some(services) = config.get("services").and_then(Value::as_object) {
        for service in services.values() {
            if let Some(group_id) = field_str(service, "groupId") {
                referenced.insert(group_id.to_string());
            }
        }
    }
    for group_id in options
        .volume_group_ids_by_id
        .values()
        .filter_map(Value::as_str)
    {
        referenced.insert(group_id.to_string());
    }
    if let Some(buckets) = config.get("buckets").and_then(Value::as_object) {
        for (bucket_id, bucket) in buckets {
            let group_id = options
                .bucket_group_ids_by_id
                .get(bucket_id)
                .and_then(Value::as_str)
                .or_else(|| field_str(bucket, "groupId"));
            if let Some(group_id) = group_id {
                referenced.insert(group_id.to_string());
            }
        }
    }
    for group_id in referenced.clone() {
        let mut parent = groups
            .get(&group_id)
            .and_then(|group| field_str(group, "groupId"))
            .map(str::to_string);
        while let Some(parent_id) = parent {
            if referenced.contains(&parent_id) {
                break;
            }
            referenced.insert(parent_id.clone());
            parent = groups
                .get(&parent_id)
                .and_then(|group| field_str(group, "groupId"))
                .map(str::to_string);
        }
    }

    for (group_id, group) in &groups {
        if group.get("isDeleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if !referenced.contains(group_id) {
            continue;
        }
        let name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(group_id);
        let mut node = prune_empty(json!({
            "address": resource_address("group", name),
            "type": "group",
            "name": name,
            "color": group.get("color").cloned().unwrap_or(Value::Null),
            "icon": group.get("icon").cloned().unwrap_or(Value::Null),
            "isCollapsed": group.get("isCollapsed").cloned().unwrap_or(Value::Null),
        }));
        if let Some(parent) = field_str(group, "groupId") {
            let parent_name = group_names_by_id
                .get(parent)
                .and_then(Value::as_str)
                .unwrap_or(parent);
            node["groupId"] = json!(parent_name);
        }
        resources.push(node);
    }

    if let Some(services) = config.get("services").and_then(Value::as_object) {
        for (service_id, service) in services {
            if service.is_null() || service.get("isDeleted").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let name = options
                .service_names_by_id
                .get(service_id)
                .and_then(Value::as_str)
                .unwrap_or(service_id);
            let image_name = service
                .get("source")
                .and_then(|source| field_str(source, "image"));
            let from_template = options
                .template_service_ids_by_id
                .get(service_id)
                .is_some_and(|id| !id.is_null());
            let database = image_name
                .filter(|_| from_template)
                .and_then(|image| database_engine_from_image(image).map(|engine| (image, engine)));
            if let Some((image, engine)) = database {
                let output = match engine {
                    "redis" => "REDIS_URL",
                    "mysql" => "MYSQL_URL",
                    "mongo" => "MONGO_URL",
                    _ => "DATABASE_URL",
                };
                let mut node = prune_empty(json!({
                    "address": resource_address("database", name),
                    "type": "database",
                    "kind": "database",
                    "engine": engine,
                    "name": name,
                    "image": image,
                    // As the SDKs write a database: the image is its source too.
                    // Without it the plan read the running image as `null`.
                    "source": { "type": "image", "image": image },
                    "output": output,
                    "defaultMountPath": if service.get("volumeMounts").and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
                        service.get("deploy").and_then(|d| d.get("requiredMountPath")).cloned().unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    },
                    "deploy": service.get("deploy").cloned().unwrap_or(Value::Null),
                    "volumeMounts": service.get("volumeMounts").cloned().unwrap_or(Value::Null),
                }));
                copy_cluster_role(service, &mut node);
                // Set after the prune: an alert threshold is an empty object
                // (`"80": {}`), and pruning it would read every alert as absent.
                let volume = database_volume_config(service, config.get("volumes"));
                if !volume.is_null() {
                    node["volume"] = volume;
                }
                if let Some(networking) =
                    networking_from_environment_config(service, service_id, options)
                {
                    node["networking"] = networking;
                }
                if let Some(variables) = service.get("variables") {
                    let pitr = pitr_variables_from_environment_config(variables);
                    if pitr.as_object().is_some_and(|vars| !vars.is_empty()) {
                        node["variables"] = pitr;
                    }
                }
                if let Some(group_id) = field_str(service, "groupId") {
                    node["groupId"] = json!(
                        group_names_by_id
                            .get(group_id)
                            .and_then(Value::as_str)
                            .unwrap_or(group_id)
                    );
                }
                if let Some(mounts) = service.get("volumeMounts").and_then(Value::as_object) {
                    for (volume_id, mount) in mounts.iter().filter(|(_, mount)| !mount.is_null()) {
                        database_mounts.push((
                            resource_addr(&node),
                            volume_id.clone(),
                            field_str(mount, "mountPath").map(str::to_string),
                        ));
                    }
                }
                resources.push(node);
                continue;
            }

            let kind = if service.get("source").and_then(|s| s.get("repo")).is_some() {
                "github"
            } else if service
                .get("source")
                .and_then(|s| field_str(s, "image"))
                .is_some_and(super::functions::is_function_image)
            {
                "function"
            } else if service.get("source").and_then(|s| s.get("image")).is_some() {
                "docker-image"
            } else if service
                .get("deploy")
                .and_then(|d| d.get("cronSchedule"))
                .is_some()
            {
                "function"
            } else {
                "empty"
            };
            let mut node = json!({
                "address": resource_address("service", name),
                "type": "service",
                "kind": kind,
                "name": name,
            });
            if let Some(source) = service.get("source") {
                let mut src = source.clone();
                if let Some(obj) = src.as_object_mut() {
                    obj.insert(
                        "type".to_string(),
                        json!(if source.get("image").is_some() {
                            "image"
                        } else {
                            "github"
                        }),
                    );
                }
                node["source"] = src;
            }
            if let Some(build) = service.get("build") {
                node["build"] = build.clone();
            }
            if let Some(deploy) = service.get("deploy") {
                node["deploy"] = deploy.clone();
            }
            if let Some(variables) = service.get("variables") {
                node["variables"] = variables_from_environment_config(variables);
            }
            if let Some(networking) =
                networking_from_environment_config(service, service_id, options)
            {
                node["networking"] = networking;
            }
            let attachments = volume_attachments_from_environment_config(
                service.get("volumeMounts"),
                &options.volume_names_by_id,
            );
            if let Some(attachments) = attachments {
                node["volumeAttachments"] = attachments;
            }
            if let Some(config_file) = service.get("configFile") {
                node["configFile"] = config_file.clone();
            }
            // Per-environment tracing switches. Railway only serialises the
            // ones that are on, so an untraced service has no block at all.
            if let Some(tracing) = service.get("tracing").filter(|t| t.is_object()) {
                node["tracing"] = tracing.clone();
            }
            // Per-environment CDN caching. Railway serialises the block only
            // while caching is on, and only the knobs that differ from the
            // edge defaults.
            if let Some(cdn) = service.get("cdn").filter(|c| c.is_object()) {
                node["cdn"] = cdn.clone();
            }
            if let Some(group_id) = field_str(service, "groupId") {
                node["groupId"] = json!(
                    group_names_by_id
                        .get(group_id)
                        .and_then(Value::as_str)
                        .unwrap_or(group_id)
                );
            }
            copy_cluster_role(service, &mut node);
            resources.push(node);
        }
    }

    if let Some(volumes) = config.get("volumes").and_then(Value::as_object) {
        for (volume_id, volume) in volumes {
            if volume.is_null() || volume.get("isDeleted").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let name = options
                .volume_names_by_id
                .get(volume_id)
                .and_then(Value::as_str)
                .unwrap_or(volume_id);
            let mut node = json!({
                "address": resource_address("volume", name),
                "type": "volume",
                "name": name,
                "config": volume,
            });
            if let Some(group_id) = options
                .volume_group_ids_by_id
                .get(volume_id)
                .and_then(Value::as_str)
            {
                node["groupId"] = json!(
                    group_names_by_id
                        .get(group_id)
                        .and_then(Value::as_str)
                        .unwrap_or(group_id)
                );
            }
            resources.push(node);
        }
    }

    if let Some(buckets) = config.get("buckets").and_then(Value::as_object) {
        for (bucket_id, bucket) in buckets {
            if bucket.is_null() || bucket.get("isDeleted").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let name = options
                .bucket_names_by_id
                .get(bucket_id)
                .and_then(Value::as_str)
                .unwrap_or(bucket_id);
            let mut node = json!({
                "address": resource_address("bucket", name),
                "type": "bucket",
                "name": name,
                "config": bucket,
            });
            let group_id = options
                .bucket_group_ids_by_id
                .get(bucket_id)
                .and_then(Value::as_str)
                .or_else(|| field_str(bucket, "groupId"));
            if let Some(group_id) = group_id {
                node["groupId"] = json!(
                    group_names_by_id
                        .get(group_id)
                        .and_then(Value::as_str)
                        .unwrap_or(group_id)
                );
            }
            resources.push(node);
        }
    }

    let mut graph = project_definition_to_graph(&json!({
        "name": options.project_name.clone().unwrap_or_else(|| "imported-project".to_string()),
        "resources": resources,
    }));
    // A database owns the volume it mounts; record that so diffs and pull can see it.
    for (database, volume_id, mount_path) in database_mounts {
        let name = options
            .volume_names_by_id
            .get(&volume_id)
            .and_then(Value::as_str)
            .unwrap_or(&volume_id);
        let to = resource_address("volume", name);
        if graph.resources.iter().any(|r| resource_addr(r) == to) {
            graph.edges.push(Edge {
                from: database,
                to,
                kind: "mount".to_string(),
                key: mount_path,
            });
        }
    }
    graph
}

/// Drop volumes a database mounts: pull renders them as the database's `volume` option.
pub fn without_database_volumes(mut graph: RailwayGraph) -> RailwayGraph {
    let databases: std::collections::HashSet<String> = graph
        .resources
        .iter()
        .filter(|r| resource_type(r) == "database")
        .map(resource_addr)
        .collect();
    let owned: std::collections::HashSet<String> = graph
        .edges
        .iter()
        .filter(|edge| edge.kind == "mount" && databases.contains(&edge.from))
        .map(|edge| edge.to.clone())
        .collect();
    graph
        .resources
        .retain(|r| !owned.contains(&resource_addr(r)));
    graph.edges.retain(|edge| !owned.contains(&edge.to));
    graph
}

/// Import a service's live networking (TCP proxies, domains) as graph state.
///
/// Databases go through this too: a public TCP proxy on a database is exposure
/// the plan has to be able to see, and the imported graph is what
/// `railway config pull` renders.
fn networking_from_environment_config(
    service: &Value,
    service_id: &str,
    options: &EnvironmentConfigToGraphOptions,
) -> Option<Value> {
    let mut networking = service.get("networking").cloned().unwrap_or(json!({}));
    if let Some(domains) = options.custom_domains_by_service_id.get(service_id) {
        networking["customDomains"] = domains.clone();
    }
    let networking = prune_empty(networking);
    if networking.as_object().is_some_and(|obj| !obj.is_empty())
        || options
            .custom_domains_by_service_id
            .contains_key(service_id)
    {
        Some(networking)
    } else {
        None
    }
}

fn is_pitr_variable(name: &str) -> bool {
    name.starts_with("WAL_ARCHIVE_")
        || name.starts_with("WAL_RECOVER_FROM_")
        || name.starts_with("BINLOG_ARCHIVE_")
        || name.starts_with("BINLOG_RECOVER_FROM_")
        || name == "POSTGRES_RECOVERY_TARGET_TIME"
        || name == "MYSQL_RECOVERY_TARGET_TIME"
}

/// PITR is variables on the database service. The rest of a template database's
/// variables stay off the graph, so a file that does not mention them cannot
/// delete them.
fn pitr_variables_from_environment_config(variables: &Value) -> Value {
    let Some(map) = variables.as_object() else {
        return json!({});
    };
    let mut kept = Map::new();
    for (key, value) in map {
        if is_pitr_variable(key) {
            kept.insert(key.clone(), value.clone());
        }
    }
    let mut imported = variables_from_environment_config(&Value::Object(kept));
    // Archive keys and secrets can come back decrypted. Never write those
    // into the pulled file as literals.
    if let Some(vars) = imported.as_object_mut() {
        for (key, value) in vars.iter_mut() {
            if pitr_value_is_credential(key) {
                let generator = value.get("generator").cloned();
                *value = json!({ "type": "preserve" });
                if let Some(generator) = generator.filter(|generator| !generator.is_null()) {
                    value
                        .as_object_mut()
                        .unwrap()
                        .insert("generator".to_string(), generator);
                }
            }
        }
    }
    imported
}

fn pitr_value_is_credential(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.contains("SECRET")
        || name.contains("PASSWORD")
        || name.contains("TOKEN")
        || name.contains("CREDENTIAL")
        || name.ends_with("_KEY")
}

fn variables_from_environment_config(variables: &Value) -> Value {
    let Some(map) = variables.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        let sealed = value.get("isSealed").and_then(Value::as_bool) == Some(true);
        let literal = value.get("value").and_then(Value::as_str);
        let masked = literal.is_none() || literal == Some("") || literal == Some("*****") || sealed;
        let mut entry = if masked {
            json!({ "type": "preserve" })
        } else {
            json!({ "type": "literal", "value": literal })
        };
        if let Some(generator) = value
            .get("generator")
            .and_then(Value::as_str)
            .filter(|generator| !generator.is_empty())
        {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("generator".to_string(), json!(generator));
            }
        }
        out.insert(key.clone(), entry);
    }
    Value::Object(out)
}

fn database_volume_config(service: &Value, volumes: Option<&Value>) -> Value {
    let Some(mounts) = service.get("volumeMounts").and_then(Value::as_object) else {
        return Value::Null;
    };
    let Some(volumes) = volumes.and_then(Value::as_object) else {
        return Value::Null;
    };
    let Some((volume_id, mount)) = mounts.iter().find(|(_, mount)| !mount.is_null()) else {
        return Value::Null;
    };
    let Some(volume) = volumes.get(volume_id).and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut kept = Map::new();
    for key in ["sizeMB", "region", "alerts", "allowOnlineResize"] {
        if let Some(value) = volume.get(key).filter(|value| !value.is_null()) {
            kept.insert(key.to_string(), value.clone());
        }
    }
    // Schedules live on the mount, not on the volume. The database helper
    // owns both, so they are read back under its `volume`.
    if let Some(schedules) = mount
        .get("backupSchedules")
        .map(sorted_backup_schedules)
        .filter(|schedules| schedules.as_array().is_some_and(|kinds| !kinds.is_empty()))
    {
        kept.insert("backupSchedules".to_string(), schedules);
    }
    if kept.is_empty() {
        Value::Null
    } else {
        Value::Object(kept)
    }
}

fn sorted_backup_schedules(schedules: &Value) -> Value {
    let Some(items) = schedules.as_array() else {
        return schedules.clone();
    };
    let mut kinds: Vec<String> = items
        .iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect();
    kinds.sort();
    kinds.dedup();
    Value::Array(kinds.into_iter().map(Value::String).collect())
}

fn volume_attachments_from_environment_config(
    volume_mounts: Option<&Value>,
    volume_names_by_id: &Map<String, Value>,
) -> Option<Value> {
    let mounts = volume_mounts.and_then(Value::as_object)?;
    let mut attachments = Map::new();
    for (volume_id, mount) in mounts {
        let Some(path) = field_str(mount, "mountPath") else {
            continue;
        };
        let name = volume_names_by_id
            .get(volume_id)
            .and_then(Value::as_str)
            .unwrap_or(volume_id);
        let mut attachment = json!({
            "volume": resource_address("volume", name),
            "mountPath": path,
        });
        if let Some(schedules) = mount.get("backupSchedules") {
            attachment["backupSchedules"] = sorted_backup_schedules(schedules);
        }
        attachments.insert(name.to_string(), attachment);
    }
    if attachments.is_empty() {
        None
    } else {
        Some(Value::Object(attachments))
    }
}

/// Live config with a staged patch merged in. A null entry removes the key.
pub fn overlay_staged(config: &Value, patch: &Value) -> Value {
    match (config, patch) {
        (Value::Object(base), Value::Object(over)) => {
            let mut merged = base.clone();
            for (key, value) in over {
                if value.is_null() {
                    merged.remove(key);
                } else {
                    let next = merged
                        .get(key)
                        .map_or_else(|| value.clone(), |current| overlay_staged(current, value));
                    merged.insert(key.clone(), next);
                }
            }
            Value::Object(merged)
        }
        (_, patch) => patch.clone(),
    }
}

/// Fields and variables (`variables.KEY`) a staged patch touches, by service name.
pub fn staged_entries(
    patch: &Value,
    service_names_by_id: &Map<String, Value>,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let mut entries = std::collections::HashMap::new();
    let Some(services) = patch.get("services").and_then(Value::as_object) else {
        return entries;
    };
    for (service_id, service) in services {
        let Some(fields) = service.as_object() else {
            continue;
        };
        let name = service_names_by_id
            .get(service_id)
            .and_then(Value::as_str)
            .unwrap_or(service_id)
            .to_string();
        let touched: &mut std::collections::HashSet<String> = entries.entry(name).or_default();
        for (field, value) in fields {
            if field == "variables" {
                if let Some(variables) = value.as_object() {
                    touched.extend(variables.keys().map(|key| format!("variables.{key}")));
                }
            } else {
                touched.insert(field.clone());
            }
        }
    }
    entries
}

pub fn compose_patch(current_config: &Value, desired_config: &Value) -> Value {
    prune_empty(add_deletion_markers(current_config, desired_config))
}

fn add_deletion_markers(current_config: &Value, desired_config: &Value) -> Value {
    let mut next = desired_config.clone();
    if let Some(volumes) = current_config.get("volumes").and_then(Value::as_object) {
        for (volume_id, current_volume) in volumes {
            if current_volume.is_null()
                || current_volume.get("isDeleted").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            if desired_config
                .get("volumes")
                .and_then(|volumes| volumes.get(volume_id))
                .is_some()
            {
                continue;
            }
            next.as_object_mut()
                .unwrap()
                .entry("volumes")
                .or_insert_with(|| json!({}))[volume_id.clone()] = json!({ "isDeleted": true });
        }
    }
    if let Some(services) = current_config.get("services").and_then(Value::as_object) {
        for (service_id, current_service) in services {
            if current_service.is_null()
                || current_service.get("isDeleted").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let desired_service = desired_config
                .get("services")
                .and_then(|s| s.get(service_id));
            if desired_service.is_none() {
                next.as_object_mut()
                    .unwrap()
                    .entry("services")
                    .or_insert_with(|| json!({}))[service_id.clone()] =
                    json!({ "isDeleted": true });
                continue;
            }
            if let Some(vars) = current_service.get("variables").and_then(Value::as_object) {
                for (variable_name, current_variable) in vars {
                    if current_variable.is_null() {
                        continue;
                    }
                    if desired_service
                        .and_then(|s| s.get("variables"))
                        .and_then(|v| v.get(variable_name))
                        .is_some()
                    {
                        continue;
                    }
                    let services = next
                        .as_object_mut()
                        .unwrap()
                        .entry("services")
                        .or_insert_with(|| json!({}));
                    let service = services
                        .as_object_mut()
                        .unwrap()
                        .entry(service_id.clone())
                        .or_insert_with(|| json!({}));
                    service
                        .as_object_mut()
                        .unwrap()
                        .entry("variables")
                        .or_insert_with(|| json!({}))[variable_name.clone()] = Value::Null;
                }
            }
        }
    }
    next
}

pub fn map_from_str(map: &[(&str, &str)]) -> Map<String, Value> {
    map.iter()
        .map(|(k, v)| ((*k).to_string(), json!(*v)))
        .collect()
}
