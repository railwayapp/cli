//! Java deploy profile (railpack java provider semantics).

use super::versions;
use crate::magicpack::types::DeployProfile;
use std::collections::BTreeMap;

pub struct Facts {
    /// gradlew at the app root (railpack's gradle discriminator).
    pub gradle: bool,
    pub gradlew_needs_chmod: bool,
    /// mvnw present → maven runs via ./mvnw.
    pub mvnw: bool,
    pub mvnw_needs_chmod: bool,
    /// Major version from gradle/wrapper/gradle-wrapper.properties.
    pub gradle_wrapper_version: Option<String>,
    /// Root build.gradle(.kts) has spring-boot markers.
    pub spring_boot: bool,
    /// pom.xml mentions org.wildfly.swarm.
    pub wildfly_swarm: bool,
    pub has_pom: bool,
}

// Kept as ported (see PORT.md).
#[allow(clippy::needless_late_init)]
pub fn profile(facts: &Facts) -> DeployProfile {
    let mut tools = BTreeMap::new();
    let mut build = Vec::new();
    let start;

    if facts.gradle {
        let gradle = facts
            .gradle_wrapper_version
            .clone()
            .unwrap_or_else(|| versions::GRADLE.to_string());
        // Gradle <= 5 can't run on modern JDKs.
        let jdk = if gradle.parse::<u32>().is_ok_and(|v| v <= 5) {
            "8"
        } else {
            versions::JDK
        };
        tools.insert("gradle".to_string(), gradle);
        tools.insert("java".to_string(), jdk.to_string());

        if facts.gradlew_needs_chmod {
            build.push("chmod +x gradlew".to_string());
        }
        build.push("./gradlew clean build -x check -x test -Pproduction".to_string());

        let port_config = if facts.spring_boot {
            "-Dserver.port=$PORT"
        } else {
            ""
        };
        start = Some(format!(
            "java $JAVA_OPTS -jar {port_config} $(ls -1 */build/libs/*jar | grep -v plain)"
        ));
    } else {
        tools.insert("maven".to_string(), versions::MAVEN.to_string());
        tools.insert("java".to_string(), versions::JDK.to_string());

        if facts.mvnw_needs_chmod {
            build.push("chmod +x mvnw".to_string());
        }
        let exe = if facts.mvnw { "./mvnw" } else { "mvn" };
        build.push(format!(
            "{exe} -DoutputFile=target/mvn-dependency-list.log -B -DskipTests clean dependency:list install -Pproduction"
        ));

        start = if facts.has_pom {
            let port_config = if facts.wildfly_swarm {
                "-Dswarm.http.port=$PORT"
            } else {
                ""
            };
            Some(format!("java {port_config} $JAVA_OPTS -jar target/*jar"))
        } else {
            Some("java $JAVA_OPTS -jar target/*jar".to_string())
        };
    }

    DeployProfile {
        spa: false,
        paths: Vec::new(),
        vm_env: BTreeMap::new(),
        install: Vec::new(),
        build,
        start,
        tools,
        corepack: false,
        apt_packages: Vec::new(),
        variables: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradle_multi_module() {
        let p = profile(&Facts {
            gradle: true,
            gradlew_needs_chmod: false,
            mvnw: false,
            mvnw_needs_chmod: false,
            gradle_wrapper_version: Some("8".into()),
            spring_boot: false,
            wildfly_swarm: false,
            has_pom: false,
        });
        assert_eq!(
            p.build,
            vec!["./gradlew clean build -x check -x test -Pproduction"]
        );
        // Empty port config leaves railpack's double space intact.
        assert_eq!(
            p.start.as_deref(),
            Some("java $JAVA_OPTS -jar  $(ls -1 */build/libs/*jar | grep -v plain)")
        );
        assert_eq!(p.tools["gradle"], "8");
        assert_eq!(p.tools["java"], versions::JDK);
    }

    #[test]
    fn old_gradle_pins_jdk8() {
        let p = profile(&Facts {
            gradle: true,
            gradlew_needs_chmod: false,
            mvnw: false,
            mvnw_needs_chmod: false,
            gradle_wrapper_version: Some("5".into()),
            spring_boot: false,
            wildfly_swarm: false,
            has_pom: false,
        });
        assert_eq!(p.tools["java"], "8");
    }

    #[test]
    fn maven_pom() {
        let p = profile(&Facts {
            gradle: false,
            gradlew_needs_chmod: false,
            mvnw: false,
            mvnw_needs_chmod: false,
            gradle_wrapper_version: None,
            spring_boot: false,
            wildfly_swarm: false,
            has_pom: true,
        });
        assert_eq!(
            p.build,
            vec![
                "mvn -DoutputFile=target/mvn-dependency-list.log -B -DskipTests clean dependency:list install -Pproduction"
            ]
        );
        assert_eq!(
            p.start.as_deref(),
            Some("java  $JAVA_OPTS -jar target/*jar")
        );
        assert_eq!(p.tools["maven"], "latest");
    }
}
