use serde_json::{Value, json};

use super::*;

/// Print this build's version, and what its local engine offers
#[derive(Debug, Parser)]
#[clap(hide = true)]
pub struct Args {
    /// Print one JSON document: the version, the commit it was built from, and the local engine's API version and
    /// features (null where the engine is not built, as on Windows)
    #[clap(long)]
    json: bool,
}

pub async fn command(args: Args) -> Result<()> {
    if args.json {
        println!("{}", document());
    } else {
        println!("railway {}", env!("CARGO_PKG_VERSION"));
    }
    Ok(())
}

/// `{ version, commit, engine }`: `engine` is exactly what `railway stack serve --version-json` prints, so a client
/// can choose a binary before starting anything.
pub fn document() -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        // The commit the binary was built from, when the build said it (`RAILWAY_BUILD_COMMIT=<sha> cargo build`).
        "commit": option_env!("RAILWAY_BUILD_COMMIT"),
        "engine": super::stack::capabilities(),
    })
}

#[cfg(all(test, not(windows)))]
mod tests {
    // A client reads the engine's contract version and features from here before it starts an engine.
    #[test]
    fn the_document_carries_the_engines_capabilities() {
        let document = super::document();
        assert_eq!(document["version"], env!("CARGO_PKG_VERSION"));
        assert!(document.get("commit").is_some());
        assert!(document["engine"]["engine"].as_u64().is_some());
        let features = document["engine"]["features"].as_array().unwrap();
        assert!(features.iter().any(|f| f == "planUp"));
    }
}
