use super::{Session, discover};
use crate::client::{ClientOptions, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{fs, path::PathBuf};

const HELP: &str = "Review managed skills in a running native profile

hermes-gateway gateway skills list [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills show PROPOSAL [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills approve PROPOSAL REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills reject PROPOSAL REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills protect NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills unprotect NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]";

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args.next().unwrap_or_else(|| "--help".into());
    if is_help(&command) {
        println!("{HELP}");
        return Ok(());
    }
    let mut root = None;
    let mut bot = None;
    let mut operands = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let path = args.next().context("--data-dir requires a path")?;
                root = Some(PathBuf::from(path));
            }
            "--bot" => bot = Some(args.next().context("--bot requires a name")?),
            _ if is_help(&arg) => {
                println!("{HELP}");
                return Ok(());
            }
            _ if arg.starts_with('-') => bail!("Unknown option {arg}. Use --help"),
            _ => operands.push(arg),
        }
    }

    let (method, mut params) = match (command.as_str(), operands.as_slice()) {
        ("list", []) => ("skill.review.list", json!({})),
        ("show", [id]) => ("skill.review.get", json!({"proposal_id": id})),
        ("approve" | "reject", [id, revision]) => {
            let method = if command == "approve" {
                "skill.review.approve"
            } else {
                "skill.review.reject"
            };
            (
                method,
                json!({"proposal_id": id, "expected_revision": revision}),
            )
        }
        ("protect" | "unprotect", [name, revision]) => {
            let revision = revision.parse::<u64>().context("Invalid skill revision")?;
            (
                "skill.protect",
                json!({"name": name, "expected_revision": revision, "protected": command == "protect"}),
            )
        }
        _ => bail!("Unknown or incomplete managed skill command. Use --help"),
    };
    if let Some(bot) = bot {
        params["bot"] = json!(bot);
    }
    let root = match root {
        Some(root) => root,
        None => Session::default_dir()?,
    };
    let root = fs::canonicalize(root).context("Could not open the profile data directory")?;
    let owner = discover(&root)
        .await?
        .context("Start the local profile gateway first")?;
    ensure!(
        owner.is_native(),
        "Managed skill reviews require the native profile gateway"
    );
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await?;
    let result = client.request(method, params).await;
    client.close();
    println!("{}", serde_json::to_string_pretty(&result?)?);
    Ok(())
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "--help" | "-h")
}
