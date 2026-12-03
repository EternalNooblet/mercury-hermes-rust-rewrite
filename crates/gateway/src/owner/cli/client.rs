//! Headless gateway client: mint a native WebSocket ticket with a deployment
//! token and issue one JSON-RPC call. This is the same transport the desktop
//! uses in Settings › Gateways › Remote.

use crate::client::{ClientOptions, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, time::Duration};

const USAGE: &str = "Mercury gateway client

Usage: hermes-gateway client --url URL [OPTIONS]

Options:
  --url URL                Gateway origin, for example http://gateway.lan:6969
  --token TOKEN            Deployment or session token
  --token-file PATH        Read the token from a file
  --allow-insecure-http    Permit plain HTTP to a non-loopback host (trusted networks only)
  --method NAME            JSON-RPC method to call (default: rpc.discover)
  --params JSON            JSON object of method parameters (default: {})
  --timeout SECONDS        Request timeout (default: 120)
  -h, --help               Show this help

The token defaults to $HERMES_DASHBOARD_SESSION_TOKEN, then $HERMES_GATEWAY_TOKEN.
The gateway URL defaults to $HERMES_GATEWAY_URL.";

pub(super) async fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let mut url = env::var("HERMES_GATEWAY_URL").ok();
    let mut token = None;
    let mut token_file = None;
    let mut allow_insecure_http = false;
    let mut method = "rpc.discover".to_owned();
    let mut params = json!({});
    let mut timeout = 120;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" | "--gateway" => {
                url = Some(args.next().context("--url requires a gateway URL")?)
            }
            "--token" => token = Some(args.next().context("--token requires a token")?),
            "--token-file" => {
                token_file = Some(PathBuf::from(
                    args.next().context("--token-file requires a path")?,
                ))
            }
            "--allow-insecure-http" | "--insecure" => allow_insecure_http = true,
            "--method" => method = args.next().context("--method requires a name")?,
            "--params" => {
                let raw = args.next().context("--params requires JSON")?;
                params = serde_json::from_str(&raw).context("--params must be a JSON object")?;
                ensure!(params.is_object(), "--params must be a JSON object");
            }
            "--timeout" => {
                timeout = args
                    .next()
                    .context("--timeout requires seconds")?
                    .parse::<u64>()
                    .context("--timeout must be whole seconds")?;
                ensure!(
                    (1..=3600).contains(&timeout),
                    "--timeout must be between 1 and 3600 seconds"
                );
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => bail!("Unknown option: {arg}. Use --help"),
        }
    }
    let url = url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .context("--url or HERMES_GATEWAY_URL is required")?
        .trim_end_matches('/')
        .to_owned();
    let token = match (token, token_file) {
        (Some(_), Some(_)) => bail!("Use --token or --token-file, not both"),
        (Some(token), None) => token,
        (None, Some(path)) => fs::read_to_string(&path)
            .with_context(|| format!("Could not read {}", path.display()))?
            .trim()
            .to_owned(),
        (None, None) => env::var("HERMES_DASHBOARD_SESSION_TOKEN")
            .or_else(|_| env::var("HERMES_GATEWAY_TOKEN"))
            .context(
                "A token is required: use --token, --token-file or HERMES_DASHBOARD_SESSION_TOKEN",
            )?,
    };
    let token = token.trim();
    ensure!(!token.is_empty(), "The gateway token must not be empty");

    let client = GatewayClient::new(ClientOptions {
        request_timeout: Duration::from_secs(timeout),
        ..ClientOptions::default()
    });
    let connecting = if allow_insecure_http {
        client.connect_remote_http(&url, token).await
    } else {
        client.connect_remote(&url, token).await
    };
    connecting.with_context(|| format!("Could not connect to {url}"))?;
    let response: Value = client
        .request(&method, params)
        .await
        .with_context(|| format!("{method} failed"))?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    client.close();
    Ok(())
}
