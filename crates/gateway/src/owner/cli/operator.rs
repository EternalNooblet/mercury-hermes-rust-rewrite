use super::{Session, admin, chat, discover};
use crate::client::{ClientError, ClientOptions, GatewayClient};
use anyhow::{Context, Result, ensure};
use hermes_library::profiles;
use serde_json::{Value, json};
use std::{borrow::Cow, env, fmt, fs, path::{Path, PathBuf}};

pub(super) enum Command {
    Chat,
    Admin,
}

impl Command {
    pub(super) fn parse(arg: &str) -> Option<Self> {
        match arg {
            "chat" => Some(Self::Chat),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub(super) async fn run(self, args: impl Iterator<Item = String>) -> Result<()> {
        let (target, args) = Target::parse(args).map_err(|error| Failure::at("arguments", error))?;
        let result = match self {
            Self::Chat => chat::run(target, args).await,
            Self::Admin => admin::run(target, args).await,
        };
        result.map_err(|error| {
            if error.downcast_ref::<Failure>().is_some() {
                return error;
            }
            let stage = if client_error(&error).is_some() { "rpc" } else { "command" };
            Failure::at(stage, error)
        })
    }
}

pub(super) enum Target {
    Local { data_dir: Option<PathBuf>, profile: Option<String> },
    Remote { url: String, token_file: Option<PathBuf>, tls_ca: Option<PathBuf> },
}

impl Target {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<(Self, Vec<String>)> {
        let (mut data_dir, mut profile, mut url, mut token_file, mut tls_ca) = (None, None, None, None, None);
        let mut command_args = Vec::new();
        while let Some(arg) = args.next() {
            let slot = match arg.as_str() {
                "--data-dir" => &mut data_dir,
                "--profile" => &mut profile,
                "--url" => &mut url,
                "--token-file" => &mut token_file,
                "--tls-ca" => &mut tls_ca,
                "--" => {
                    command_args.push(arg);
                    command_args.extend(args);
                    break;
                }
                _ => {
                    command_args.push(arg);
                    continue;
                }
            };
            ensure!(slot.is_none(), "{arg} may only be supplied once");
            let value = args.next().filter(|value| !value.is_empty() && !value.starts_with("--"))
                .with_context(|| format!("{arg} requires a value"))?;
            *slot = Some(value);
        }
        let target = if let Some(url) = url {
            ensure!(data_dir.is_none() && profile.is_none(), "Use --url or a local profile, not both");
            Self::Remote { url, token_file: token_file.map(PathBuf::from), tls_ca: tls_ca.map(PathBuf::from) }
        } else {
            ensure!(token_file.is_none() && tls_ca.is_none(), "--token-file and --tls-ca require --url");
            Self::Local { data_dir: data_dir.map(PathBuf::from), profile }
        };
        Ok((target, command_args))
    }

    pub(super) async fn connect(&self) -> Result<GatewayClient> {
        match self {
            Self::Local { data_dir, profile } => {
                let home = profile_home(data_dir.as_deref(), profile.as_deref())
                    .map_err(|error| Failure::at("profile", error))?;
                let owner = discover(&home).await
                    .and_then(|owner| owner.context("No running gateway owns this profile"))
                    .and_then(|owner| {
                        ensure!(owner.is_native(), "The profile owner is not a native Hermes Rust gateway");
                        Ok(owner)
                    })
                    .map_err(|error| Failure::at("discovery", error))?;
                let client = GatewayClient::new(ClientOptions::default());
                owner.connect(&client).await.map_err(|error| Failure::at("connect", error))?;
                Ok(client)
            }
            Self::Remote { url, token_file, tls_ca } => {
                let token = read_token(token_file.as_deref()).map_err(|error| Failure::at("credentials", error))?;
                let client = GatewayClient::new(ClientOptions { tls_ca: tls_ca.clone(), ..ClientOptions::default() });
                client.connect_remote(url.trim(), token.trim()).await
                    .map_err(|error| Failure::at("connect", error))?;
                Ok(client)
            }
        }
    }
}

fn profile_home<'a>(root: Option<&'a Path>, name: Option<&str>) -> Result<Cow<'a, Path>> {
    let root = match root {
        Some(path) => Cow::Borrowed(path),
        None => Cow::Owned(Session::default_dir()?),
    };
    let Some(name) = name.filter(|name| *name != "default") else {
        ensure!(root.metadata().context("Could not open profile directory")?.is_dir(), "Profile path is not a directory");
        return Ok(root);
    };
    ensure!(profiles::valid_name(name), "Invalid profile name: use lowercase letters, digits, hyphens and underscores, starting with a letter or digit");
    let registry = root.join("profiles");
    ensure!(registry.symlink_metadata().context("Could not open named profile registry")?.is_dir(), "Named profiles must be stored in a regular directory");
    let home = registry.join(name);
    ensure!(home.symlink_metadata().with_context(|| format!("Could not open profile {name}"))?.is_dir(), "Profile {name} is not a regular directory");
    Ok(Cow::Owned(home))
}

fn read_token(path: Option<&Path>) -> Result<String> {
    let token = match path {
        Some(path) => fs::read_to_string(path).context("Could not read gateway token file")?,
        None => env::var("HERMES_DASHBOARD_SESSION_TOKEN")
            .or_else(|_| env::var("HERMES_GATEWAY_TOKEN"))
            .context("Supply --token-file or set HERMES_DASHBOARD_SESSION_TOKEN or HERMES_GATEWAY_TOKEN")?,
    };
    ensure!(!token.trim().is_empty(), "The gateway token must not be empty");
    Ok(token)
}

#[derive(Debug)]
struct Failure {
    stage: &'static str,
    source: anyhow::Error,
}

impl Failure {
    fn at(stage: &'static str, source: impl Into<anyhow::Error>) -> anyhow::Error {
        Self { stage, source: source.into() }.into()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Operator failed at {}", self.stage)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn client_error(error: &anyhow::Error) -> Option<&ClientError> {
    error.chain().find_map(|source| source.downcast_ref::<ClientError>())
}

pub(super) fn error_json(error: &anyhow::Error) -> Option<Value> {
    let failure = error.downcast_ref::<Failure>()?;
    let client = client_error(&failure.source);
    let mut detail = match client {
        Some(ClientError::Rpc { code, message, data }) => {
            json!({"stage":failure.stage,"code":code,"message":message,"data":data})
        }
        _ => json!({"stage":failure.stage,"message":format!("{:#}", failure.source)}),
    };
    if let Some(reason) = client.and_then(ClientError::reason) {
        detail["reason"] = json!(reason);
    }
    Some(json!({"error":detail}))
}
