mod docker_compose;
mod dotenv;
mod fly;
mod framework;
mod health_check;
mod heroku;
mod library_calls;
mod monorepo;
mod netlify;
pub(crate) mod package;
mod railway;
mod structured_config;
mod vercel;

use crate::magicpack::signal::Signal;

/// Returns the default set of signals in registration order.
/// Registration order IS the priority — first signal wins field-level conflicts.
pub fn default_signals() -> Vec<Box<dyn Signal>> {
    vec![
        Box::new(railway::RailwaySignal::new()),
        Box::new(fly::FlySignal::new()),
        Box::new(vercel::VercelSignal::new()),
        Box::new(netlify::NetlifySignal::new()),
        Box::new(heroku::HerokuSignal::new()),
        Box::new(docker_compose::DockerComposeSignal::new()),
        Box::new(dotenv::DotEnvSignal::new()),
        Box::new(structured_config::StructuredConfigSignal::new()),
        Box::new(package::PackageSignal::new()),
        Box::new(framework::FrameworkSignal::new()),
        // health_check: source-file import+path co-occurrence detection
        Box::new(health_check::HealthCheckSignal::new()),
        // library_calls is last — lowest priority for env vars
        Box::new(library_calls::LibraryCallsSignal::new()),
        // monorepo after all others — only emits monorepo info, not services or context
        Box::new(monorepo::MonorepoSignal::new()),
    ]
}

// -- Individual signal constructors for benchmarking --

pub fn library_calls_signal() -> Box<dyn Signal> {
    Box::new(library_calls::LibraryCallsSignal::new())
}

pub fn package_signal() -> Box<dyn Signal> {
    Box::new(package::PackageSignal::new())
}

pub fn framework_signal() -> Box<dyn Signal> {
    Box::new(framework::FrameworkSignal::new())
}

pub fn dotenv_signal() -> Box<dyn Signal> {
    Box::new(dotenv::DotEnvSignal::new())
}

pub fn structured_config_signal() -> Box<dyn Signal> {
    Box::new(structured_config::StructuredConfigSignal::new())
}
