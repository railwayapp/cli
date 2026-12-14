use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::*;
use crate::commands::sandbox_daemon::base::paths::state_dir;
use crate::commands::sandbox_daemon::plan::Origin;
use crate::commands::sandbox_daemon::plan::snapshot::DeployedFacts;

/// The planner's cases: a Railway file's definition and what the case asks of the planner (`plan_fixtures/inputs`).
const CASES: &[(&str, &str)] = &[
    ("demo", include_str!("../plan_fixtures/inputs/demo.json")),
    (
        "demo-router-8080",
        include_str!("../plan_fixtures/inputs/demo-router-8080.json"),
    ),
    (
        "demo-public-domains",
        include_str!("../plan_fixtures/inputs/demo-public-domains.json"),
    ),
    (
        "demo-instance",
        include_str!("../plan_fixtures/inputs/demo-instance.json"),
    ),
    (
        "demo-only-api",
        include_str!("../plan_fixtures/inputs/demo-only-api.json"),
    ),
    (
        "demo-without-cache",
        include_str!("../plan_fixtures/inputs/demo-without-cache.json"),
    ),
    (
        "demo-attach-cache",
        include_str!("../plan_fixtures/inputs/demo-attach-cache.json"),
    ),
    (
        "demo-mount-db",
        include_str!("../plan_fixtures/inputs/demo-mount-db.json"),
    ),
    (
        "demo-image-web",
        include_str!("../plan_fixtures/inputs/demo-image-web.json"),
    ),
    (
        "demo-overrides",
        include_str!("../plan_fixtures/inputs/demo-overrides.json"),
    ),
    (
        "databases",
        include_str!("../plan_fixtures/inputs/databases.json"),
    ),
    (
        "policies",
        include_str!("../plan_fixtures/inputs/policies.json"),
    ),
    ("ports", include_str!("../plan_fixtures/inputs/ports.json")),
    ("names", include_str!("../plan_fixtures/inputs/names.json")),
    (
        "volumes",
        include_str!("../plan_fixtures/inputs/volumes.json"),
    ),
    (
        "broken-refs",
        include_str!("../plan_fixtures/inputs/broken-refs.json"),
    ),
    (
        "github-clone",
        include_str!("../plan_fixtures/inputs/github-clone.json"),
    ),
    ("money", include_str!("../plan_fixtures/inputs/money.json")),
    (
        "sdk-minimal",
        include_str!("../plan_fixtures/inputs/sdk-minimal.json"),
    ),
    (
        "sdk-todo-list",
        include_str!("../plan_fixtures/inputs/sdk-todo-list.json"),
    ),
    (
        "sdk-api-postgres-bucket",
        include_str!("../plan_fixtures/inputs/sdk-api-postgres-bucket.json"),
    ),
    (
        "sdk-workers",
        include_str!("../plan_fixtures/inputs/sdk-workers.json"),
    ),
    (
        "sdk-function",
        include_str!("../plan_fixtures/inputs/sdk-function.json"),
    ),
    (
        "conformance",
        include_str!("../plan_fixtures/inputs/conformance.json"),
    ),
];

fn case(name: &str) -> Json {
    let (_, input) = CASES.iter().find(|(n, _)| *n == name).unwrap();
    Json::parse(input).unwrap()
}

/// The plan of a case, as the planner makes it: a ready-made plan for the tests of what comes after planning.
pub(crate) fn planned(name: &str) -> Value {
    let input = case(name);
    plan_value(&input["project"], &inputs_of(&input["inputs"]))
}

/// The checkout a service is built from, by its directory.
type HeadOf = Box<dyn Fn(&str) -> Option<CheckoutHead>>;

/// What a test plans a definition with: the planner's inputs, and the machine's answers it may change.
struct Inputs {
    plan: local::PlanInputs,
    /// Whether a mounted directory already holds data.
    holds_data: bool,
    /// The checkout a service is built from, by its directory.
    checkout_head: Option<HeadOf>,
}

impl std::ops::Deref for Inputs {
    type Target = local::PlanInputs;
    fn deref(&self) -> &Self::Target {
        &self.plan
    }
}

impl std::ops::DerefMut for Inputs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.plan
    }
}

/// The test's machine: each published port on its own number, a secret named for its key, a repository cloned under
/// `/clones`.
struct Machine<'a>(&'a Inputs);

impl PlanEnv for Machine<'_> {
    fn host_port(&mut self, _key: &str, internal: u16) -> u16 {
        internal
    }
    fn secret(&mut self, key: &str, _length: usize, _alphabet: &str) -> String {
        format!("secret-for-{key}")
    }
    fn resolve_repo(&self, repo: &str) -> (String, bool) {
        (format!("/clones/{repo}"), true)
    }
    fn holds_data(&self, _directory: &str) -> bool {
        self.0.holds_data
    }
    fn checkout_head(&self, directory: &str) -> Option<CheckoutHead> {
        self.0
            .checkout_head
            .as_ref()
            .and_then(|read| read(directory))
    }
}

/// A definition planned as the Railway file's is.
fn plan_local(definition: impl Into<Json>, inputs: &Inputs) -> Result<LocalPlan, String> {
    local::plan_local(
        &project_of(&definition.into()),
        &inputs.plan,
        &mut Machine(inputs),
    )
}

/// The planner's inputs for a case: fixed machine answers, with what the case overrides.
fn inputs_of(given: &(impl Into<Json> + Clone)) -> Inputs {
    let given: Json = given.clone().into();
    let field = |k: &str| given.get(k).filter(|v| !v.is_null()).map(Json::to_value);
    Inputs {
        plan: local::PlanInputs {
            root: "/project".into(),
            environment: "local".into(),
            router_port: field("routerPort")
                .and_then(|v| v.as_u64())
                .map(|p| p as u16)
                .unwrap_or(80),
            overrides: field("overrides")
                .map(|v| serde_json::from_value(v).unwrap())
                .unwrap_or_default(),
            max_replicas: 2,
            instance: field("instance").and_then(|v| v.as_str().map(String::from)),
            public_domains: field("publicDomains").map(|v| serde_json::from_value(v).unwrap()),
            slice: field("slice")
                .map(|v| serde_json::from_value(v).unwrap())
                .unwrap_or_default(),
            front: Front::RailwayFile,
            ..Default::default()
        },
        holds_data: false,
        checkout_head: None,
    }
}

fn plan_value(project: &Json, inputs: &Inputs) -> Value {
    serde_json::to_value(plan_local(project, inputs).unwrap()).unwrap()
}

// What the planner makes of each case, as facts (plan/facts.rs: services, sources, ports, replicas, resolved
// variables, routes, what is off, blocked or warned of): the demo in full, every other demo-* case as what it
// changes from the demo.
#[test]
fn every_case_plans_its_facts() {
    use crate::commands::sandbox_daemon::plan::facts;
    let demo = planned("demo");
    assert_eq!(PLAN_FACTS.len(), CASES.len());
    for (name, want) in PLAN_FACTS {
        let plan = planned(name);
        let got = if name.starts_with("demo-") {
            facts::delta(&demo, &plan)
        } else {
            facts::of(&plan)
        };
        assert_eq!(got.join("\n"), want.trim(), "{name}");
    }
}

const PLAN_FACTS: &[(&str, &str)] = &[
    (
        "demo",
        r#"
service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
env web API_URL=http://api.launchpad.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
env api BUCKET_ACCESS_KEY_ID=secret-for-storage.ACCESS_KEY_ID (config uploads.ACCESS_KEY_ID)
env api BUCKET_ENDPOINT=http://storage.railway.internal:7070 (config uploads.ENDPOINT)
env api BUCKET_NAME=uploads-local (config uploads.BUCKET)
env api BUCKET_SECRET_ACCESS_KEY=secret-for-storage.SECRET_ACCESS_KEY (config uploads.SECRET_ACCESS_KEY)
env api DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
env api HELLO_URL=http://hello.railway.internal:3000 (config hello.RAILWAY_PRIVATE_DOMAIN, hello.PORT)
env api PAYMENTS_API_KEY= (missing)
env api REDIS_URL=redis://default:secret-for-cache.REDIS_PASSWORD@cache.railway.internal:6379 (config cache.REDIS_URL)
env api SESSION_SECRET=secret-for-api.SESSION_SECRET (generated)
env api WEB_ORIGIN=http://web.launchpad.localhost (config web.RAILWAY_PUBLIC_DOMAIN)
service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
env worker DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
env worker REDIS_URL=redis://default:secret-for-cache.REDIS_PASSWORD@cache.railway.internal:6379 (config cache.REDIS_URL)
service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
service heartbeat: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=*/5 * * * *
env heartbeat DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
service db: database image ghcr.io/railwayapp-templates/postgres-ssl:18 port=5432 replicas=1/1 restart=on-failure public=- depends=[] volumes=[db-data:/var/lib/postgresql/data] pre=0 cron=-
env db POSTGRES_PASSWORD=secret-for-db.POSTGRES_PASSWORD (generated)
env db database: DATABASE_PUBLIC_URL,DATABASE_URL,PGDATA,PGDATABASE,PGHOST,PGPASSWORD,PGPORT,PGUSER,POSTGRES_DB,POSTGRES_USER,SSL_CERT_DAYS
service cache: database image railwayapp/redis:8.2 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache-data:/bitnami] pre=0 cron=-
env cache REDIS_PASSWORD=secret-for-cache.REDIS_PASSWORD (generated)
env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
router 80
route web.launchpad.localhost -> web:8080 listen=80 external=false
route api.launchpad.localhost -> api:8080 listen=80 external=false
route hello.launchpad.localhost -> hello:3000 listen=80 external=false
route storage.launchpad.localhost -> railway-storage:7070 listen=80 external=false
volume cache-data
volume db-data
volume worker-journal
bucket uploads
not emulated api
not emulated public URLs
warning api
storage port=7070
"#,
    ),
    (
        "demo-router-8080",
        r#"
- service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- env web API_URL=http://api.launchpad.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
- service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
- env api WEB_ORIGIN=http://web.launchpad.localhost (config web.RAILWAY_PUBLIC_DOMAIN)
- service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- router 80
- route web.launchpad.localhost -> web:8080 listen=80 external=false
- route api.launchpad.localhost -> api:8080 listen=80 external=false
- route hello.launchpad.localhost -> hello:3000 listen=80 external=false
- route storage.launchpad.localhost -> railway-storage:7070 listen=80 external=false
+ service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost:8080 depends=[] volumes=[] pre=0 cron=-
+ env web API_URL=http://api.launchpad.localhost:8080 (config api.RAILWAY_PUBLIC_DOMAIN)
+ service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost:8080 depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
+ env api WEB_ORIGIN=http://web.launchpad.localhost:8080 (config web.RAILWAY_PUBLIC_DOMAIN)
+ service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad.localhost:8080 depends=[] volumes=[] pre=0 cron=-
+ router 8080
+ route web.launchpad.localhost -> web:8080 listen=8080 external=false
+ route api.launchpad.localhost -> api:8080 listen=8080 external=false
+ route hello.launchpad.localhost -> hello:3000 listen=8080 external=false
+ route storage.launchpad.localhost -> railway-storage:7070 listen=8080 external=false
"#,
    ),
    (
        "demo-public-domains",
        r#"
- service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- env web API_URL=http://api.launchpad.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
- service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
- env api WEB_ORIGIN=http://web.launchpad.localhost (config web.RAILWAY_PUBLIC_DOMAIN)
- route web.launchpad.localhost -> web:8080 listen=80 external=false
- route api.launchpad.localhost -> api:8080 listen=80 external=false
- not emulated public URLs
+ service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=https://web-abc.up.railway.app depends=[] volumes=[] pre=0 cron=-
+ env web API_URL=https://api-abc.up.railway.app (config api.RAILWAY_PUBLIC_DOMAIN)
+ service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=https://api-abc.up.railway.app depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
+ env api WEB_ORIGIN=https://web-abc.up.railway.app (config web.RAILWAY_PUBLIC_DOMAIN)
+ route web-abc.up.railway.app -> web:8080 listen=8101 external=true
+ route api-abc.up.railway.app -> api:8080 listen=8102 external=true
"#,
    ),
    (
        "demo-instance",
        r#"
- service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- env web API_URL=http://api.launchpad.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
- service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
- env api WEB_ORIGIN=http://web.launchpad.localhost (config web.RAILWAY_PUBLIC_DOMAIN)
- service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- route web.launchpad.localhost -> web:8080 listen=80 external=false
- route api.launchpad.localhost -> api:8080 listen=80 external=false
- route hello.launchpad.localhost -> hello:3000 listen=80 external=false
- route storage.launchpad.localhost -> railway-storage:7070 listen=80 external=false
+ service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad-pr-42.localhost depends=[] volumes=[] pre=0 cron=-
+ env web API_URL=http://api.launchpad-pr-42.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
+ service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad-pr-42.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
+ env api WEB_ORIGIN=http://web.launchpad-pr-42.localhost (config web.RAILWAY_PUBLIC_DOMAIN)
+ service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad-pr-42.localhost depends=[] volumes=[] pre=0 cron=-
+ route web.launchpad-pr-42.localhost -> web:8080 listen=80 external=false
+ route api.launchpad-pr-42.localhost -> api:8080 listen=80 external=false
+ route hello.launchpad-pr-42.localhost -> hello:3000 listen=80 external=false
+ route storage.launchpad-pr-42.localhost -> railway-storage:7070 listen=80 external=false
"#,
    ),
    (
        "demo-only-api",
        r#"
- service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- env web API_URL=http://api.launchpad.localhost (config api.RAILWAY_PUBLIC_DOMAIN)
- service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
- env worker DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
- env worker REDIS_URL=redis://default:secret-for-cache.REDIS_PASSWORD@cache.railway.internal:6379 (config cache.REDIS_URL)
- service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
- service heartbeat: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=*/5 * * * *
- env heartbeat DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
- route web.launchpad.localhost -> web:8080 listen=80 external=false
- route hello.launchpad.localhost -> hello:3000 listen=80 external=false
- volume worker-journal
+ off web
+ off worker
+ off hello
+ off heartbeat
+ off ref api -> web [WEB_ORIGIN]
+ off ref api -> hello [HELLO_URL]
"#,
    ),
    (
        "demo-without-cache",
        r#"
- service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
- service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
- service cache: database image railwayapp/redis:8.2 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache-data:/bitnami] pre=0 cron=-
- env cache REDIS_PASSWORD=secret-for-cache.REDIS_PASSWORD (generated)
- env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
- volume cache-data
+ service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,railway-storage] volumes=[] pre=1 cron=-
+ service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db] volumes=[worker-journal:/data] pre=0 cron=-
+ off cache
+ warning worker
+ off ref api -> cache [REDIS_URL]
+ off ref worker -> cache [REDIS_URL]
"#,
    ),
    (
        "demo-attach-cache",
        r#"
- service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,cache,railway-storage] volumes=[] pre=1 cron=-
- service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
- service cache: database image railwayapp/redis:8.2 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache-data:/bitnami] pre=0 cron=-
- env cache REDIS_PASSWORD=secret-for-cache.REDIS_PASSWORD (generated)
- env cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
- volume cache-data
+ service api: code build /project/apps/api start=bun run src/index.ts port=8080 replicas=2/3 restart=on-failure public=http://api.launchpad.localhost depends=[db,railway-storage] volumes=[] pre=1 cron=-
+ service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db] volumes=[worker-journal:/data] pre=0 cron=-
+ off cache
+ attached cache
+ warning cache
+ off ref api -> cache [REDIS_URL]
+ off ref worker -> cache [REDIS_URL]
"#,
    ),
    (
        "demo-mount-db",
        r#"
- volume db-data
"#,
    ),
    (
        "demo-image-web",
        r#"
- service web: code build /project/apps/web start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
+ service web: code image registry.example/web:abc123 port=8080 replicas=1/1 restart=on-failure public=http://web.launchpad.localhost depends=[] volumes=[] pre=0 cron=-
"#,
    ),
    (
        "demo-overrides",
        r#"
- env api PAYMENTS_API_KEY= (missing)
- service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db,cache] volumes=[worker-journal:/data] pre=0 cron=-
- env worker REDIS_URL=redis://default:secret-for-cache.REDIS_PASSWORD@cache.railway.internal:6379 (config cache.REDIS_URL)
- warning api
+ env api PAYMENTS_API_KEY=pk_local (override)
+ service worker: code build /project/apps/worker start=python main.py port=8080 replicas=1/1 restart=on-failure public=- depends=[db] volumes=[worker-journal:/data] pre=0 cron=-
+ env worker REDIS_URL=redis://elsewhere:6379 (override)
"#,
    ),
    (
        "databases",
        r#"
service postgres: database image postgres:latest port=5432 replicas=1/1 restart=on-failure public=- depends=[] volumes=[postgres-data:/data] pre=0 cron=-
env postgres POSTGRES_PASSWORD=secret-for-postgres.POSTGRES_PASSWORD (generated)
env postgres database: DATABASE_PUBLIC_URL,DATABASE_URL,PGDATA,PGDATABASE,PGHOST,PGPASSWORD,PGPORT,PGUSER,POSTGRES_DB,POSTGRES_USER,SSL_CERT_DAYS
service redis: database image redis:latest port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[redis-data:/data] pre=0 cron=-
env redis REDIS_PASSWORD=secret-for-redis.REDIS_PASSWORD (generated)
env redis database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
service mysql: database image mysql:latest port=3306 replicas=1/1 restart=on-failure public=- depends=[] volumes=[mysql-data:/data] pre=0 cron=-
env mysql MYSQL_ROOT_PASSWORD=secret-for-mysql.MYSQL_ROOT_PASSWORD (generated)
env mysql database: MYSQLDATABASE,MYSQLHOST,MYSQLPASSWORD,MYSQLPORT,MYSQLUSER,MYSQL_DATABASE,MYSQL_PUBLIC_URL,MYSQL_URL
service mongo: database image mongo:latest port=27017 replicas=1/1 restart=on-failure public=- depends=[] volumes=[mongo-data:/data] pre=0 cron=-
env mongo MONGO_INITDB_ROOT_PASSWORD=secret-for-mongo.MONGO_INITDB_ROOT_PASSWORD (generated)
env mongo database: MONGOHOST,MONGOPASSWORD,MONGOPORT,MONGOUSER,MONGO_INITDB_ROOT_USERNAME,MONGO_PUBLIC_URL,MONGO_URL
router 80
volume mongo-data
volume mysql-data
volume postgres-data
volume redis-data
"#,
    ),
    (
        "policies",
        r#"
service default: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
service always: image image busybox:1.36 port=8080 replicas=1/1 restart=always public=- depends=[] volumes=[] pre=0 cron=-
service capped: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure:4 public=- depends=[] volumes=[] pre=0 cron=-
service once: image image busybox:1.36 port=8080 replicas=1/1 restart=no public=- depends=[] volumes=[] pre=0 cron=-
service nightly: image image busybox:1.36 port=8080 replicas=1/3 restart=no public=- depends=[] volumes=[] pre=1 cron=0 2 * * *
router 80
not emulated nightly
"#,
    ),
    (
        "ports",
        r#"
service explicit: image image busybox:1.36 port=3000 replicas=1/1 restart=on-failure public=http://explicit.ports.localhost depends=[] volumes=[] pre=0 cron=-
env explicit PORT=3000 (config)
service domain: image image busybox:1.36 port=9000 replicas=1/1 restart=on-failure public=http://domain.ports.localhost depends=[] volumes=[] pre=0 cron=-
service plain: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=http://plain.ports.localhost depends=[] volumes=[] pre=0 cron=-
service fn: function image busybox:1.36 port=3000 replicas=1/1 restart=on-failure public=http://fn.ports.localhost depends=[] volumes=[] pre=0 cron=-
service tcp: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
router 80
route explicit.ports.localhost -> explicit:3000 listen=80 external=false
route domain.ports.localhost -> domain:9000 listen=80 external=false
route plain.ports.localhost -> plain:8080 listen=80 external=false
route fn.ports.localhost -> fn:3000 listen=80 external=false
not emulated domain
"#,
    ),
    (
        "names",
        r#"
service My API: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
service my-api: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
service railway-router: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
router 80
"#,
    ),
    (
        "volumes",
        r#"
service attached: image image busybox:1.36 port=8080 replicas=1/3 restart=on-failure public=- depends=[] volumes=[uploads:/srv/uploads] pre=0 cron=-
service raw: image image busybox:1.36 port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[cache:/var/cache] pre=0 cron=-
router 80
volume cache
volume uploads
not emulated attached
"#,
    ),
    (
        "broken-refs",
        r#"
service a: image image busybox port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
env a GHOST= (config nobody.URL)
env a LOOP= (config)
env a TEAM= (config shared.TEAM_TOKEN)
router 80
warning a
warning a
warning a
"#,
    ),
    (
        "github-clone",
        r#"
service web: code build /clones/acme/web/apps/web start=- port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
router 80
"#,
    ),
    (
        "money",
        r#"
service shop: image image busybox port=8080 replicas=1/1 restart=on-failure public=- depends=[] volumes=[] pre=0 cron=-
env shop PRICE=costs $5 (config)
router 80
warning shop
"#,
    ),
    (
        "sdk-minimal",
        r#"
service web: code build /clones/acme/minimal-web start=pnpm start port=8080 replicas=1/1 restart=on-failure public=http://web.minimal-web.localhost depends=[] volumes=[] pre=0 cron=-
env web NODE_ENV=production (config)
router 80
route web.minimal-web.localhost -> web:8080 listen=80 external=false
"#,
    ),
    (
        "sdk-todo-list",
        r#"
service api-cache: database image railwayapp/redis:8.2 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[api-cache-data:/bitnami] pre=0 cron=-
env api-cache REDIS_PASSWORD=secret-for-api-cache.REDIS_PASSWORD (generated)
env api-cache database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
service backend: code build /clones/futurepastori/todo-iac-example/apps/backend start=pnpm --filter backend start port=3000 replicas=1/1 restart=on-failure public=http://backend.todo-list.localhost depends=[api-cache] volumes=[] pre=0 cron=-
env backend CORS_ORIGIN=frontend.todo-list.localhost (config frontend.RAILWAY_PUBLIC_DOMAIN)
env backend PORT=3000 (config)
env backend REDIS_URL=redis://default:secret-for-api-cache.REDIS_PASSWORD@api-cache.railway.internal:6379 (config api-cache.REDIS_URL)
service frontend: code build /clones/futurepastori/todo-iac-example/apps/frontend start=pnpm --filter frontend preview -- --port ${PORT:-4173} port=8080 replicas=2/5 restart=on-failure public=http://frontend.todo-list.localhost depends=[] volumes=[] pre=1 cron=-
env frontend VITE_API_URL=http://backend.todo-list.localhost (config backend.RAILWAY_PUBLIC_DOMAIN)
router 80
route backend.todo-list.localhost -> backend:3000 listen=80 external=false
route frontend.todo-list.localhost -> frontend:8080 listen=80 external=false
volume api-cache-data
not emulated frontend
not emulated public URLs
"#,
    ),
    (
        "sdk-api-postgres-bucket",
        r#"
service Postgres: database image ghcr.io/railwayapp-templates/postgres-ssl:18 port=5432 replicas=1/1 restart=on-failure public=- depends=[] volumes=[postgres-data:/var/lib/postgresql/data] pre=0 cron=-
env Postgres POSTGRES_PASSWORD=secret-for-Postgres.POSTGRES_PASSWORD (generated)
env Postgres database: DATABASE_PUBLIC_URL,DATABASE_URL,PGDATA,PGDATABASE,PGHOST,PGPASSWORD,PGPORT,PGUSER,POSTGRES_DB,POSTGRES_USER,SSL_CERT_DAYS
service api: code build /clones/acme/api/apps/api start=pnpm --filter api start port=3000 replicas=2/2 restart=on-failure public=http://api.api-with-data.localhost depends=[postgres] volumes=[] pre=0 cron=-
env api DATABASE_URL=postgresql://postgres:secret-for-Postgres.POSTGRES_PASSWORD@postgres.railway.internal:5432/railway (config Postgres.DATABASE_URL)
env api NODE_ENV=production (config)
env api S3_BUCKET=uploads (config)
env api SESSION_SECRET=secret-for-api.SESSION_SECRET (generated)
router 80
route api.api-with-data.localhost -> api:3000 listen=80 external=false
route storage.api-with-data.localhost -> railway-storage:7070 listen=80 external=false
volume postgres-data
bucket uploads
not emulated api
storage port=7070
"#,
    ),
    (
        "sdk-workers",
        r#"
service queue: database image railwayapp/redis:8.2 port=6379 replicas=1/1 restart=on-failure public=- depends=[] volumes=[queue-data:/bitnami] pre=0 cron=-
env queue REDIS_PASSWORD=secret-for-queue.REDIS_PASSWORD (generated)
env queue database: REDISHOST,REDISPASSWORD,REDISPORT,REDISUSER,REDIS_PUBLIC_URL,REDIS_URL
service worker: code build /clones/acme/background-workers start=pnpm worker:start port=8080 replicas=2/4 restart=on-failure public=- depends=[queue] volumes=[] pre=0 cron=-
env worker QUEUE_URL=redis://default:secret-for-queue.REDIS_PASSWORD@queue.railway.internal:6379 (config queue.REDIS_URL)
env worker WORKER_CONCURRENCY=8 (config)
service scheduler: code build /clones/acme/background-workers start=pnpm jobs:nightly port=8080 replicas=1/1 restart=no public=- depends=[queue] volumes=[] pre=0 cron=0 2 * * *
env scheduler QUEUE_URL=redis://default:secret-for-queue.REDIS_PASSWORD@queue.railway.internal:6379 (config queue.REDIS_URL)
router 80
volume queue-data
not emulated worker
"#,
    ),
    (
        "sdk-function",
        r#"
service db: database image ghcr.io/railwayapp-templates/postgres-ssl:18 port=5432 replicas=1/1 restart=on-failure public=- depends=[] volumes=[db-data:/var/lib/postgresql/data] pre=0 cron=-
env db POSTGRES_PASSWORD=secret-for-db.POSTGRES_PASSWORD (generated)
env db database: DATABASE_PUBLIC_URL,DATABASE_URL,PGDATA,PGDATABASE,PGHOST,PGPASSWORD,PGPORT,PGUSER,POSTGRES_DB,POSTGRES_USER,SSL_CERT_DAYS
service hello: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=on-failure public=http://hello.functions.localhost depends=[] volumes=[] pre=0 cron=-
service nightly-cleanup: function image ghcr.io/railwayapp/function-bun:1.4.0 port=3000 replicas=1/1 restart=no public=- depends=[db] volumes=[] pre=0 cron=0 2 * * *
env nightly-cleanup DATABASE_URL=postgresql://postgres:secret-for-db.POSTGRES_PASSWORD@db.railway.internal:5432/railway (config db.DATABASE_URL)
router 80
route hello.functions.localhost -> hello:3000 listen=80 external=false
volume db-data
not emulated hello
"#,
    ),
    (
        "conformance",
        r#"
service api: code build /project/apps/api start=node server.js port=8080 replicas=1/1 restart=on-failure public=http://api.conformance-project.localhost depends=[] volumes=[] pre=0 cron=-
router 80
route api.conformance-project.localhost -> api:8080 listen=80 external=false
"#,
    ),
];

#[test]
fn the_slice_is_checked_against_the_project() {
    let input = case("demo");
    let mut inputs = inputs_of(&json!({}));
    inputs.slice = Slice {
        only: Some(vec!["nope".into()]),
        ..Default::default()
    };
    let error = plan_local(&input["project"], &inputs).unwrap_err();
    assert!(error.starts_with("Slice names nope (only), but the project has no such service. It has: web, api, worker, hello, heartbeat, db, cache."), "{error}");

    inputs.slice = Slice {
        tree: Some(vec!["db".into()]),
        ..Default::default()
    };
    assert!(plan_local(&input["project"], &inputs).unwrap_err().starts_with("Slice names db as tree, but nothing here says where its code is: it runs the image ghcr.io/railwayapp-templates/postgres-ssl:18."));
    // A function named as tree is refused, in words true of a function: its code is its code file.
    inputs.slice = Slice {
        tree: Some(vec!["heartbeat".into()]),
        ..Default::default()
    };
    let error = plan_local(&input["project"], &inputs).unwrap_err();
    assert!(
        error.starts_with("Slice names heartbeat as tree, but heartbeat is a function: its code is its code file in the Railway file, run in the function's image (")
            && error.ends_with("Name it in only, not tree, and it runs from the file's code."),
        "{error}"
    );
    assert!(!error.contains("root directory"), "{error}");

    inputs.slice = Slice {
        attach: Some(vec!["cache".into()]),
        ..Default::default()
    };
    assert!(
        plan_local(&input["project"], &inputs)
            .unwrap_err()
            .starts_with("--attach-private-network names cache, which runs in this slice.")
    );
}

#[test]
fn a_template_source_is_skipped_and_platform_features_are_said() {
    let project = json!({ "name": "t", "resources": [
        { "address": "service.tpl", "type": "service", "name": "tpl", "kind": "template", "source": { "type": "template" } },
        { "address": "service.cdn", "type": "service", "name": "cdn", "source": { "type": "image", "image": "busybox", "autoUpdates": { "type": "patch" } }, "cdn": true, "tracing": true, "deploy": { "sleepApplication": true } },
        { "address": "database.odd", "type": "database", "name": "odd", "engine": "cockroach", "image": "cockroach" },
    ]});
    let plan = plan_local(&project, &inputs_of(&json!({}))).unwrap();
    assert_eq!(
        plan.services
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["cdn", "odd"]
    );
    let said: Vec<String> = plan
        .warnings
        .iter()
        .map(|n| format!("{}: {}", n.subject, n.message))
        .collect();
    assert!(
        said.contains(&"tpl: template sources have no local equivalent; skipped".to_string()),
        "{said:?}"
    );
    assert!(said.contains(&"odd: database engine \"cockroach\" has no variable recipe; it runs with the variables in the file only".to_string()), "{said:?}");
    let not: Vec<&str> = plan
        .not_emulated
        .iter()
        .map(|n| n.message.as_str())
        .collect();
    for feature in [
        "CDN caching",
        "tracing",
        "serverless sleep",
        "image auto-updates",
    ] {
        assert!(
            not.contains(&format!("{feature} is a platform feature; ignored locally").as_str()),
            "{feature}: {not:?}"
        );
    }
    assert_eq!(plan.service_by_name("odd").unwrap().port, None);
}

#[test]
fn a_mounted_database_takes_the_environments_credentials_and_a_deployed_image() {
    let input = case("demo");
    let mut inputs = inputs_of(&json!({ "slice": { "mounts": { "db": "/data/pg" } } }));
    inputs.credentials = BTreeMap::from([(
        "db".to_string(),
        [("POSTGRES_PASSWORD".to_string(), "theirs".to_string())]
            .into_iter()
            .collect(),
    )]);
    inputs.deployed = BTreeMap::from([(
        "web".to_string(),
        DeployedFacts {
            image: "registry/web:1".into(),
            digest: Some("sha256:abc".into()),
            start_command: None,
            ..Default::default()
        },
    )]);
    let plan = plan_local(&input["project"], &inputs).unwrap();
    let db = plan.service_by_name("db").unwrap();
    assert_eq!(db.env["POSTGRES_PASSWORD"].value, "theirs");
    assert_eq!(db.env["POSTGRES_PASSWORD"].origin, Origin::Environment);
    assert!(
        plan.service_by_name("api").unwrap().env["DATABASE_URL"]
            .value
            .contains(":theirs@db.railway.internal")
    );
    let web = plan.service_by_name("web").unwrap();
    assert_eq!(web.image, "registry/web@sha256:abc");
    assert!(web.build.is_none() && web.start.is_none());
    assert_eq!(
        web.fallback.as_ref().unwrap().image,
        "railway-dev/launchpad-web:latest"
    );

    // Data in the directory and no credentials for it: the plan refuses.
    let mut inputs = inputs_of(&json!({ "slice": { "mounts": { "db": "/data/pg" } } }));
    inputs.holds_data = true;
    let plan = plan_local(&input["project"], &inputs).unwrap();
    let blocked = plan.blocked.unwrap();
    assert_eq!(blocked[0].subject, "db");
    assert!(
        blocked[0]
            .message
            .starts_with("/data/pg already holds this database's data")
    );
}

fn node_present() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

const TINY: &str = r#"export default {
  name: "tiny",
  resources: [
    { type: "database", name: "db", engine: "postgres", image: "postgres:16", defaultMountPath: "/var/lib/postgresql/data" },
    { name: "web", source: { type: "image", image: "busybox" }, deploy: { healthcheckPath: "/" },
      variables: { DATABASE_URL: { type: "reference", resource: "database.db", output: "DATABASE_URL" }, TOKEN: { type: "preserve" } } },
  ],
};
"#;

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".railway")).unwrap();
    std::fs::write(dir.path().join(".railway/railway.ts"), TINY).unwrap();
    dir
}

// A file and no environment: secrets and ports kept in .railway/local/state.json, the router on the
// first free port, a held port moved (and the plan made again with it), local.env read, no API.
#[test]
fn a_workspace_plans_and_keeps_its_state() {
    if !node_present() {
        eprintln!("skipped: no node");
        return;
    }
    let dir = workspace();
    std::fs::write(
        dir.path().join(".railway/local.env"),
        "TOKEN=from-local-env\n",
    )
    .unwrap();
    let free = |port: u16| port != 80 && port != 5432;
    let nested = dir.path().join("apps");
    std::fs::create_dir_all(&nested).unwrap();
    let plan = plan_from_workspace_with(&nested, &WorkspaceOptions::default(), &free).unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    assert_eq!(std::fs::canonicalize(&plan.root).unwrap(), root);
    assert_eq!(plan.router.port, 8080);
    let db = plan.service_by_name("db").unwrap();
    assert_eq!(db.tcp[0].host, 15432);
    assert!(
        db.env["DATABASE_PUBLIC_URL"]
            .value
            .contains("localhost:15432")
    );
    let web = plan.service_by_name("web").unwrap();
    assert_eq!(web.env["TOKEN"].value, "from-local-env");
    assert_eq!(
        web.public_url.as_deref(),
        Some("http://web.tiny.localhost:8080")
    );
    let password = db.env["POSTGRES_PASSWORD"].value.clone();
    assert_eq!(password.len(), 32);

    let state_dir = crate::commands::sandbox_daemon::base::paths::state_dir(&root);
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_dir.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state["ports"]["router"], 8080);
    assert_eq!(state["ports"]["db:5432"], 15432);
    assert_eq!(state["secrets"]["db.POSTGRES_PASSWORD"], password);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(state_dir.join("state.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Again: the same password, the same ports, and a remembered slice, start timeout and frame origins.
    let options = WorkspaceOptions {
        slice: Some(Slice {
            only: Some(vec!["web".into()]),
            ..Default::default()
        }),
        start_timeout: Some(900.0),
        frame_origins: Some(vec!["https://railway.com".into()]),
        ..Default::default()
    };
    let again = plan_from_workspace_with(dir.path(), &options, &free).unwrap();
    assert_eq!(
        again.service_by_name("db").unwrap().env["POSTGRES_PASSWORD"].value,
        password
    );
    assert_eq!(again.router.port, 8080);
    assert_eq!(
        again
            .service_by_name("web")
            .unwrap()
            .healthcheck
            .as_ref()
            .unwrap()
            .timeout_sec,
        900
    );
    assert_eq!(
        again.router.frame_origins.as_deref(),
        Some(&["https://railway.com".to_string()][..])
    );
    let third = plan_from_workspace_with(dir.path(), &WorkspaceOptions::default(), &free).unwrap();
    assert_eq!(
        third.services.len(),
        2,
        "the slice only names web; db comes with it"
    );
    let forgotten = plan_from_workspace_with(
        dir.path(),
        &WorkspaceOptions {
            slice: Some(Slice::default()),
            ..Default::default()
        },
        &free,
    )
    .unwrap();
    assert!(forgotten.off.is_empty());
}

// The state's own logic, without node.
#[test]
fn ports_move_off_a_held_port_and_stay_with_a_running_holder() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = WorkspaceState::open_in(
        &state_dir(dir.path()),
        dir.path(),
        HashSet::from(["db".to_string()]),
    )
    .unwrap();
    assert_eq!(state.host_port("db", 5432), 5432);
    assert_eq!(state.host_port("cache", 6379), 6379);
    // 5432 is held by our own running db: kept. 6379 is held by something else: moved to 16379.
    assert!(state.settle_ports(&|port| port != 5432 && port != 6379));
    assert_eq!(state.port("db:5432"), Some(5432));
    assert_eq!(state.port("cache:6379"), Some(16379));
    assert_eq!(state.router_port(&|port| port != 80).unwrap(), 8080);
    assert_eq!(
        state.router_port(&|_| false).unwrap_err().to_string(),
        "None of the ports 80, 8080, 8880, 18080, 28080 or 28081-28480 is free for the local router."
    );
    let secret = state.secret("x.PASSWORD", 12, "ab");
    assert!(secret.len() == 12 && secret.chars().all(|c| c == 'a' || c == 'b'));
    assert_eq!(state.secret("x.PASSWORD", 12, "ab"), secret);
}

// A workspace planned from its Railway file with spares: the public service takes the first spare (its public URL and
// the router's external route), the binding is kept in state.json and survives a replan, and with none left the
// warning says so. Without spares nothing changes.
#[test]
fn a_public_service_takes_a_spare_address_and_keeps_it_across_replans() {
    let project = serde_json::json!({
        "name": "empty-app",
        "resources": [
            { "type": "service", "name": "web", "source": { "type": "image", "image": "nginx" }, "networking": { "serviceDomains": { "web": {} } } },
        ],
    });
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let free = |_: u16| true;
    let options = WorkspaceOptions {
        spare_domains: Some(vec![
            "app-1.up.railway.app@8101".into(),
            "app-2.up.railway.app@8102".into(),
        ]),
        ..Default::default()
    };
    let plain = {
        let other = tempfile::tempdir().unwrap();
        let mut state =
            WorkspaceState::open_in(&state_dir(other.path()), other.path(), HashSet::new())
                .unwrap();
        plan_with_state(
            &Json::from(&project),
            other.path(),
            &mut state,
            &WorkspaceOptions::default(),
            &free,
        )
        .unwrap()
    };
    let web_plain = plain.service_by_name("web").unwrap().clone();
    if web_plain.public_domain.is_none() {
        eprintln!("skipped: the fixture's web is not public in this planner");
        return;
    }
    let mut state = WorkspaceState::open_in(&state_dir(root), root, HashSet::new()).unwrap();
    let plan = plan_with_state(&Json::from(&project), root, &mut state, &options, &free).unwrap();
    let web = plan.service_by_name("web").unwrap();
    assert_eq!(web.public_domain.as_deref(), Some("app-1.up.railway.app"));
    assert_eq!(
        web.public_url.as_deref(),
        Some("https://app-1.up.railway.app")
    );
    assert!(
        plan.router
            .routes
            .iter()
            .any(|r| r.host == "app-1.up.railway.app" && r.listen == 8101 && r.external),
        "{:?}",
        plan.router.routes
    );
    let kept: Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::commands::sandbox_daemon::base::paths::state_dir(root).join("state.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(kept["spareBound"]["web"], "app-1.up.railway.app@8101");
    // A replan (a file write): the same address, with the spares remembered.
    let mut state = WorkspaceState::open_in(&state_dir(root), root, HashSet::new()).unwrap();
    let again = plan_with_state(
        &Json::from(&project),
        root,
        &mut state,
        &WorkspaceOptions::default(),
        &free,
    )
    .unwrap();
    assert_eq!(
        again
            .service_by_name("web")
            .unwrap()
            .public_domain
            .as_deref(),
        Some("app-1.up.railway.app")
    );
    // More public services than spares: the one left keeps its localhost name, and the warning says so.
    let two = serde_json::json!({
        "name": "empty-app",
        "resources": [
            { "type": "service", "name": "web", "source": { "type": "image", "image": "nginx" }, "networking": { "serviceDomains": { "web": {} } } },
            { "type": "service", "name": "api", "source": { "type": "image", "image": "nginx" }, "networking": { "serviceDomains": { "api": {} } } },
        ],
    });
    let short = tempfile::tempdir().unwrap();
    let mut state =
        WorkspaceState::open_in(&state_dir(short.path()), short.path(), HashSet::new()).unwrap();
    let one = WorkspaceOptions {
        spare_domains: Some(vec!["x.up.railway.app@8101".into()]),
        ..Default::default()
    };
    let plan = plan_with_state(&Json::from(&two), short.path(), &mut state, &one, &free).unwrap();
    let bound: Vec<&str> = plan
        .services
        .iter()
        .filter_map(|s| s.public_domain.as_deref())
        .filter(|d| *d == "x.up.railway.app")
        .collect();
    assert_eq!(bound.len(), 1);
    let left = plan
        .services
        .iter()
        .find(|s| s.public_domain.as_deref() != Some("x.up.railway.app"))
        .unwrap();
    assert!(
        left.public_domain
            .as_deref()
            .unwrap()
            .ends_with(".localhost")
    );
    assert!(
        plan.warnings.iter().any(|w| w.subject == left.name
            && w.message
                .starts_with("no spare public address is left for it (1 given, all bound)")),
        "{:?}",
        plan.warnings
    );
    // Without spares: the plan is the one it was.
    assert_eq!(
        plain.service_by_name("web").unwrap().public_domain,
        web_plain.public_domain
    );
}

/// Two plans of one workspace at once each read `state.json`, change their part and write the whole: without the state
/// directory held from the read to the write, the second write loses the first's change (a newly bound spare address,
/// a moved port). Both changes land.
#[test]
fn two_changes_of_one_state_at_once_both_land() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let (opened, wait_opened) = std::sync::mpsc::channel::<()>();
    let first = {
        let root = root.clone();
        std::thread::spawn(move || {
            let mut state =
                WorkspaceState::open_in(&state_dir(&root), &root, Default::default()).unwrap();
            opened.send(()).unwrap();
            // The other plan starts while this one has read and not yet written.
            std::thread::sleep(std::time::Duration::from_millis(300));
            state.set(
                "spareBound",
                Some(json!({ "web": "app-1.up.railway.app@8101" })),
            );
            state.save().unwrap();
        })
    };
    wait_opened.recv().unwrap();
    let second = {
        let root = root.clone();
        std::thread::spawn(move || {
            let mut state =
                WorkspaceState::open_in(&state_dir(&root), &root, Default::default()).unwrap();
            state.set("startTimeout", Some(json!(900)));
            state.save().unwrap();
        })
    };
    first.join().unwrap();
    second.join().unwrap();
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::commands::sandbox_daemon::base::paths::state_dir(&root).join(STATE_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (
            saved["spareBound"]["web"].clone(),
            saved["startTimeout"].clone()
        ),
        (json!("app-1.up.railway.app@8101"), json!(900)),
        "{saved}"
    );
}

// with the environment's facts beside the Railway
// file, a function the file declares with its code file and the slice names runs the file's code (the evaluator's
// `./run.sh <base64>`), not the environment's deployed copy; its schedule and image are the file's. A function the
// slice does not name keeps the deployed copy, as before; so does every other service.
#[test]
fn a_function_the_slice_names_runs_the_checkouts_code_file_not_the_deployed_copy() {
    let input = case("demo");
    let file_start = input["project"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "heartbeat")
        .unwrap()["deploy"]["startCommand"]
        .as_str()
        .unwrap()
        .to_string();
    let deployed = || {
        BTreeMap::from([
            (
                "heartbeat".to_string(),
                DeployedFacts {
                    image: "ghcr.io/railwayapp/function-bun:1.3.0".into(),
                    digest: Some("sha256:old".into()),
                    start_command: Some("./run.sh b2xkIGNvZGU=".into()),
                    ..Default::default()
                },
            ),
            (
                "web".to_string(),
                DeployedFacts {
                    image: "registry/web:1".into(),
                    digest: Some("sha256:abc".into()),
                    start_command: None,
                    ..Default::default()
                },
            ),
        ])
    };
    let mut inputs =
        inputs_of(&json!({ "slice": { "only": ["web", "api", "worker", "heartbeat"] } }));
    inputs.deployed = deployed();
    let plan = plan_local(&input["project"], &inputs).unwrap();
    let heartbeat = plan.service_by_name("heartbeat").unwrap();
    assert_eq!(heartbeat.start.as_deref(), Some(file_start.as_str()));
    assert!(heartbeat.deployed.is_none());
    assert_eq!(heartbeat.image, "ghcr.io/railwayapp/function-bun:1.4.0");
    assert_eq!(heartbeat.cron.as_deref(), Some("*/5 * * * *"));
    // Every other service the environment deployed still runs what it deployed.
    let web = plan.service_by_name("web").unwrap();
    assert_eq!(web.image, "registry/web@sha256:abc");

    // Not named by the slice (no `only`): the deployed copy, as before.
    let mut inputs = inputs_of(&json!({}));
    inputs.deployed = deployed();
    let plan = plan_local(&input["project"], &inputs).unwrap();
    let heartbeat = plan.service_by_name("heartbeat").unwrap();
    assert_eq!(heartbeat.start.as_deref(), Some("./run.sh b2xkIGNvZGU="));
    assert!(heartbeat.deployed.is_some());
}

/// The Railway file's plan gives a service deployed from a repository the git variables of the checkout it is built
/// from, as the snapshot's does (snapshot.rs `git_variables`), and every service the replica's id and region.
#[test]
fn a_repository_service_built_here_has_the_checkouts_git_variables() {
    let input = case("github-clone");
    let mut inputs = inputs_of(&input["inputs"]);
    inputs.checkout_head = Some(Box::new(|directory| {
        assert_eq!(directory, "/clones/acme/web");
        Some(
            crate::commands::sandbox_daemon::plan::snapshot::CheckoutHead {
                commit: "abc123".into(),
                author: "Ada".into(),
                branch: Some("main".into()),
                message: "Ship it".into(),
                origin: None,
            },
        )
    }));
    let plan = plan_local(&input["project"], &inputs).unwrap();
    let service = &plan.services[0];
    let get = |name: &str| service.env.get(name).map(|e| e.value.as_str());
    assert_eq!(get("RAILWAY_GIT_COMMIT_SHA"), Some("abc123"));
    assert_eq!(get("RAILWAY_GIT_AUTHOR"), Some("Ada"));
    assert_eq!(get("RAILWAY_GIT_BRANCH"), Some("main"));
    assert_eq!(get("RAILWAY_GIT_COMMIT_MESSAGE"), Some("Ship it"));
    assert_eq!(get("RAILWAY_GIT_REPO_OWNER"), Some("acme"));
    assert_eq!(get("RAILWAY_GIT_REPO_NAME"), Some("web"));
    assert!(get("RAILWAY_REPLICA_ID").is_some());
    assert_eq!(get("RAILWAY_REPLICA_REGION"), Some("us-west2"));
}
