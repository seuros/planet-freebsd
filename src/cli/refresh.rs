use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, ensure};
use serde::Deserialize;
use usage_rs::{Args, RunAsyncWith};

use super::Build;
use crate::{app::App, config::Config, published};

/// Poll feeds and report changes compared with the production site
#[derive(Args, Debug)]
#[usage(effect = "write")]
pub struct Refresh {
    /// Deploy the generated site with Wrangler only if published feeds differ
    #[usage(long)]
    pub deploy: bool,
}

#[derive(Deserialize)]
struct Launchbay {
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    cloudflare: Option<Cloudflare>,
}

#[derive(Deserialize)]
struct Cloudflare {
    verify_url: String,
    config: PathBuf,
}

impl RunAsyncWith<&App> for Refresh {
    type Output = anyhow::Result<()>;

    async fn run_async_with(self, app: &App) -> Self::Output {
        let manifest =
            std::fs::read_to_string("launchbay.toml").context("reading launchbay.toml")?;
        let launch: Launchbay = toml::from_str(&manifest).context("parsing launchbay.toml")?;
        let target = launch
            .targets
            .into_iter()
            .find(|t| t.name == "production")
            .and_then(|t| t.cloudflare)
            .context("no production Cloudflare target in launchbay.toml")?;
        let config = Config::load(&app.config)?;
        let out = Path::new("public");
        Build { out: out.into(), state: "state.json".into(), force: false, offline: false }
            .run(&config)
            .await?;
        let changes =
            published::compare(out, &target.verify_url, Path::new("published.json")).await?;
        if changes.is_empty() {
            println!("No feed changes since the last deployment. Skipping deploy.");
        } else {
            println!("Changed since the last deployment: {}", changes.join(", "));
            if self.deploy {
                let status = Command::new("bunx")
                    .args(["wrangler", "deploy", "--config"])
                    .arg(target.config)
                    .status()
                    .context("starting bunx wrangler deploy")?;
                ensure!(status.success(), "wrangler deploy failed: {status}");
            } else {
                println!("Preview only; nothing deployed.");
            }
        }
        Ok(())
    }
}
