// Static Regex patterns use compile-time string literals — construction is infallible.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::DirFiles;
use crate::magicpack::deploy;
use crate::magicpack::fs::FileSystem;
use crate::magicpack::signals::package::common::{
    detect_framework, dir_string, parse_mise_toml, parse_tool_versions, read_text,
    strip_version_prefix,
};
use crate::magicpack::types::{
    Commands, DirContext, Healthcheck, JavaConfig, Language, LanguageConfig, PackageManagerInfo,
    RuntimeInfo,
};

/// Matches <java.version>21</java.version> in pom.xml.
static JAVA_VERSION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<java\.version>([0-9]+)</java\.version>").unwrap());

/// Matches <maven.compiler.source>21</maven.compiler.source> in pom.xml.
static MAVEN_COMPILER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<maven\.compiler\.source>([0-9]+)</maven\.compiler\.source>").unwrap()
});

/// Matches sourceCompatibility or targetCompatibility in build.gradle.
static GRADLE_JAVA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:sourceCompatibility|targetCompatibility)[ \t]*=[ \t]*['"]?([0-9]+)['"]?"#)
        .unwrap()
});

/// Matches JavaLanguageVersion.of(21) in build.gradle.kts toolchain blocks.
static GRADLE_TOOLCHAIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"JavaLanguageVersion\.of\((\d+)\)"#).unwrap());

/// Matches <release>21</release> in pom.xml (maven-compiler-plugin 3.6+).
static MAVEN_RELEASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<release>([0-9]+)</release>").unwrap());

pub(super) fn generate(dir: &Path, files: &DirFiles, fs: &dyn FileSystem) -> Option<DirContext> {
    // gradlew alone marks a gradle project root (multi-module builds keep
    // build.gradle in submodules only) — railpack detects on pom.* | gradlew.
    let has_gradle = files.build_gradle || files.build_gradle_kts || files.gradlew;
    if !files.pom_xml && !has_gradle {
        return None;
    }

    let is_maven = files.pom_xml;
    let build_tool = if is_maven { "maven" } else { "gradle" };

    // Read build file content for dependency/version detection
    let build_content = if is_maven {
        read_text(fs, &dir.join("pom.xml"))
    } else if files.build_gradle_kts {
        read_text(fs, &dir.join("build.gradle.kts"))
    } else {
        read_text(fs, &dir.join("build.gradle"))
    };

    // -- Runtime version --
    let (version, source) = detect_java_version(dir, files, build_content.as_deref(), is_maven, fs);

    let runtime = RuntimeInfo {
        name: "java".into(),
        version,
        source,
    };

    // -- Package manager --
    let package_manager = PackageManagerInfo {
        name: build_tool.into(),
        version: None,
    };

    // -- Dependencies (rough text matching on build file) --
    let content = build_content.as_deref().unwrap_or("");

    let framework_patterns: &[(&str, &str)] = &[
        ("spring-boot", "spring-boot"),
        ("org.springframework.boot", "spring-boot"),
        ("quarkus", "quarkus"),
        ("micronaut", "micronaut"),
        ("grails", "grails"),
        ("vertx", "vertx"),
    ];
    // Use the whole content as a single "dep" for matching
    let content_as_dep = [content];
    let framework = detect_framework(&content_as_dep, framework_patterns).map(String::from);

    // -- Commands --
    let build_tool_wrapper = files.gradlew || files.mvnw;

    let (build_cmd, start_cmd) = if is_maven {
        let prefix = if files.mvnw { "./mvnw" } else { "mvn" };
        let port_cfg = detect_port_config(content, framework.as_deref(), is_maven);
        (
            format!("{prefix} -B -DskipTests clean package -Pproduction"),
            format!("java {port_cfg}$JAVA_OPTS -jar target/*jar")
                .trim()
                .to_string(),
        )
    } else {
        let prefix = if files.gradlew { "./gradlew" } else { "gradle" };
        let port_cfg = detect_port_config(content, framework.as_deref(), is_maven);
        (
            format!("{prefix} clean build -x check -x test -Pproduction"),
            // Filter out -plain jars — Gradle produces both app.jar and app-plain.jar;
            // the -plain jar has no dependencies bundled and won't run.
            format!(
                "java {port_cfg}$JAVA_OPTS -jar $(find build/libs -name '*jar' ! -name '*-plain*' | head -1)"
            )
            .trim()
            .to_string(),
        )
    };

    let dev = if is_maven {
        let prefix = if files.mvnw { "./mvnw" } else { "mvn" };
        match framework.as_deref() {
            Some("spring-boot") => Some(format!("{prefix} spring-boot:run")),
            Some("quarkus") => Some(format!("{prefix} quarkus:dev")),
            Some("micronaut") => Some(format!("{prefix} mn:run")),
            _ => Some(format!("{prefix} compile exec:java")),
        }
    } else {
        let prefix = if files.gradlew { "./gradlew" } else { "gradle" };
        match framework.as_deref() {
            Some("spring-boot") | Some("grails") => Some(format!("{prefix} bootRun")),
            Some("quarkus") => Some(format!("{prefix} quarkusDev")),
            Some("micronaut") | Some("vertx") => Some(format!("{prefix} run")),
            _ => Some(format!("{prefix} run")),
        }
    };

    let commands = Commands {
        install: None,
        build: Some(build_cmd),
        start: Some(start_cmd),
        dev,
    };

    // -- Health check --
    let healthcheck = match framework.as_deref() {
        Some("spring-boot") | Some("grails") if content.contains("actuator") => {
            Some(Healthcheck::Path("/actuator/health".into()))
        }
        Some("quarkus") if content.contains("smallrye-health") => {
            Some(Healthcheck::Path("/q/health".into()))
        }
        Some("micronaut") if content.contains("micronaut-management") => {
            Some(Healthcheck::Path("/health".into()))
        }
        _ => None,
    };

    // -- System deps --
    let system_deps = vec!["ca-certificates".into()];

    // -- Language config --
    let has_flyway = content.contains("flyway");
    let has_liquibase = content.contains("liquibase");
    let language_config = LanguageConfig::Java(JavaConfig {
        build_tool_wrapper,
        has_flyway,
        has_liquibase,
    });

    // -- Deploy profile (railpack parity) --
    // Railpack's gradle/maven split keys on gradlew presence, spring-boot
    // detection reads only the root build.gradle(.kts), and executables get a
    // chmod only when the wrapper bit is missing.
    let root_gradle_content = read_text(fs, &dir.join("build.gradle"))
        .or_else(|| read_text(fs, &dir.join("build.gradle.kts")))
        .unwrap_or_default();
    let spring_boot = root_gradle_content.contains("org.springframework.boot:spring-boot")
        || root_gradle_content.contains("spring-boot-gradle-plugin")
        || root_gradle_content.contains("org.springframework.boot")
        || root_gradle_content.contains("org.grails:grails-");
    let pom_content = if files.pom_xml {
        read_text(fs, &dir.join("pom.xml")).unwrap_or_default()
    } else {
        String::new()
    };
    let deploy = deploy::java::profile(&deploy::java::Facts {
        gradle: files.gradlew,
        gradlew_needs_chmod: files.gradlew && !is_executable(&dir.join("gradlew")),
        mvnw: files.mvnw,
        mvnw_needs_chmod: files.mvnw && !is_executable(&dir.join("mvnw")),
        gradle_wrapper_version: gradle_wrapper_major(dir, fs),
        spring_boot,
        wildfly_swarm: pom_content.contains("<groupId>org.wildfly.swarm"),
        has_pom: files.pom_xml,
    });

    Some(DirContext {
        dir: dir_string(dir),
        language: Some(Language::Java),
        runtime: Some(runtime),
        framework,
        package_manager: Some(package_manager),
        language_config: Some(language_config),
        output_dir: None,
        commands,
        deploy: Some(deploy),
        healthcheck,
        env: Vec::new(),
        system_deps,
    })
}

/// Executable bit check on the real filesystem; in-memory test filesystems
/// have no mode bits, so absence of metadata counts as executable (no chmod).
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(true)
}

/// Major version from gradle/wrapper/gradle-wrapper.properties
/// (`distributionUrl=...gradle-8.5-bin.zip` → "8").
fn gradle_wrapper_major(dir: &Path, fs: &dyn FileSystem) -> Option<String> {
    let props = read_text(fs, &dir.join("gradle/wrapper/gradle-wrapper.properties"))?;
    let line = props
        .lines()
        .find(|l| l.trim_start().starts_with("distributionUrl"))?;
    let after = line.split("gradle-").nth(1)?;
    let version: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    version
        .split('.')
        .next()
        .filter(|major| !major.is_empty())
        .map(String::from)
}

/// Detect Java version from .java-version, build file, .tool-versions, or .mise.toml.
fn detect_java_version(
    dir: &Path,
    files: &DirFiles,
    build_content: Option<&str>,
    is_maven: bool,
    fs: &dyn FileSystem,
) -> (Option<String>, Option<String>) {
    // 1. .java-version
    if files.java_version {
        if let Some(raw) = read_text(fs, &dir.join(".java-version")) {
            let v = strip_version_prefix(&raw);
            if !v.is_empty() {
                return (Some(v), Some(".java-version".into()));
            }
        }
    }

    // 2. Build file
    if let Some(content) = build_content {
        if is_maven {
            // pom.xml: <java.version>21</java.version>
            if let Some(caps) = JAVA_VERSION_RE.captures(content) {
                if let Some(v) = caps.get(1) {
                    return (Some(v.as_str().to_string()), Some("pom.xml".into()));
                }
            }
            // pom.xml: <maven.compiler.source>21</maven.compiler.source>
            if let Some(caps) = MAVEN_COMPILER_RE.captures(content) {
                if let Some(v) = caps.get(1) {
                    return (Some(v.as_str().to_string()), Some("pom.xml".into()));
                }
            }
            // pom.xml: <release>21</release> (maven-compiler-plugin 3.6+)
            if let Some(caps) = MAVEN_RELEASE_RE.captures(content) {
                if let Some(v) = caps.get(1) {
                    return (Some(v.as_str().to_string()), Some("pom.xml".into()));
                }
            }
        } else {
            // build.gradle: sourceCompatibility = 21
            if let Some(caps) = GRADLE_JAVA_RE.captures(content) {
                if let Some(v) = caps.get(1) {
                    let source_file = if files.build_gradle_kts {
                        "build.gradle.kts"
                    } else {
                        "build.gradle"
                    };
                    return (Some(v.as_str().to_string()), Some(source_file.into()));
                }
            }
            // build.gradle.kts: JavaLanguageVersion.of(21) (toolchain API)
            if let Some(caps) = GRADLE_TOOLCHAIN_RE.captures(content) {
                if let Some(v) = caps.get(1) {
                    let source_file = if files.build_gradle_kts {
                        "build.gradle.kts"
                    } else {
                        "build.gradle"
                    };
                    return (Some(v.as_str().to_string()), Some(source_file.into()));
                }
            }
        }
    }

    // 3. .tool-versions
    if files.tool_versions {
        if let Some(content) = read_text(fs, &dir.join(".tool-versions")) {
            if let Some(v) = parse_tool_versions(&content, "java") {
                return (Some(v), Some(".tool-versions".into()));
            }
        }
    }

    // 4. .mise.toml
    if files.mise_toml {
        if let Some(content) = read_text(fs, &dir.join(".mise.toml")) {
            if let Some(v) = parse_mise_toml(&content, "java") {
                return (Some(v), Some(".mise.toml".into()));
            }
        }
    }

    (None, None)
}

/// Detect port configuration flag based on framework and build file content.
fn detect_port_config(content: &str, framework: Option<&str>, is_maven: bool) -> &'static str {
    // Grails runs on Spring Boot — same port config
    match framework {
        Some("spring-boot") | Some("grails") => return "-Dserver.port=$PORT ",
        Some("quarkus") => return "-Dquarkus.http.port=$PORT ",
        Some("micronaut") => return "-Dmicronaut.server.port=$PORT ",
        Some("vertx") => return "",
        _ => {}
    }

    // Fallback: detect from build file content
    if is_maven {
        if content.contains("org.wildfly.swarm") {
            "-Dswarm.http.port=$PORT "
        } else if content.contains("org.springframework.boot") && content.contains("spring-boot") {
            "-Dserver.port=$PORT "
        } else {
            ""
        }
    } else if content.contains("org.springframework.boot:spring-boot")
        || content.contains("spring-boot-gradle-plugin")
        || content.contains("org.springframework.boot")
    {
        "-Dserver.port=$PORT "
    } else {
        ""
    }
}
