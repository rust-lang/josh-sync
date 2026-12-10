use anyhow::Context;
use clap::Parser;
use rustc_josh_sync::SyncContext;
use rustc_josh_sync::config::{JoshConfig, PullRequestConfig, load_config};
use rustc_josh_sync::josh::{JoshProxy, try_install_josh_proxy};
use rustc_josh_sync::sync::{
    DEFAULT_UPSTREAM_REPO, FilterVersion, GitProtocol, GitSync, PullMode, RustcPullError,
};
use rustc_josh_sync::utils::{get_current_head_sha, nightly_date_to_sha, prompt};
use std::path::{Path, PathBuf};
use toml_edit::Document;

const DEFAULT_CONFIG_PATH: &str = "josh-sync.toml";
const EXIT_CODE_NOTHING_TO_PULL: i32 = 2;

#[derive(clap::Parser)]
struct Args {
    #[clap(subcommand)]
    cmd: Command,
}

#[derive(clap::Parser)]
enum Command {
    /// Initialize a config file and an empty `rust-version` file for this repository.
    Init,
    /// Pull changes from the main `rust-lang/rust` repository.
    /// This creates new commits that should be then merged into this subtree repository.
    Pull {
        /// Override the upstream repository from which we pull changes.
        /// Can be used to perform experimental pulls e.g. to test changes in the subtree repository
        /// that have not yet been merged in `rust-lang/rust`.
        #[clap(long, default_value(DEFAULT_UPSTREAM_REPO))]
        upstream_repo: String,

        /// Override the rustc commit that we should pull from.
        /// By default, josh-sync will pull from rustc's HEAD (latest commit).
        ///
        /// If you use the "Nightly" pull mode, set this to a nightly date (e.g. `2026-09-19`),
        /// and josh-sync will figure out the corresponding upstream commit from it.
        #[clap(long)]
        upstream_commit: Option<String>,

        /// By default, the `pull` command will exit with status code 2 if there is nothing to pull,
        /// and reset git to the original state.
        /// If you instead want to exit successfully and keep the intermediate changes
        /// in that case, pass this flag.
        #[clap(long)]
        allow_noop: bool,
        #[clap(flatten)]
        shared: SharedArgs,
    },
    /// Push changes into the main `rust-lang/rust` repository `branch` of a `rustc` fork under
    /// the given GitHub `username`.
    /// The pushed branch should then be merged into the `rustc` repository.
    Push {
        /// Branch that should be pushed to your remote
        branch: String,

        /// Your GitHub usename where the fork is located
        username: String,

        /// Which protocol to use to push the resulting commit to your fork's branch.
        #[clap(long, default_value = "https")]
        protocol: GitProtocolCli,

        #[clap(flatten)]
        shared: SharedArgs,
    },
}

#[derive(clap::ValueEnum, Clone)]
enum GitProtocolCli {
    Https,
    Ssh,
}

#[derive(clap::Parser)]
struct SharedArgs {
    /// Path to the josh-sync TOML config file.
    #[clap(long, default_value(DEFAULT_CONFIG_PATH))]
    config_path: PathBuf,

    /// Path to a file storing the last synchronized rustc commit.
    #[clap(long)]
    rust_version_path: Option<PathBuf>,

    /// Path to the josh-proxy binary to be used.
    /// If not specified, it will be installed automatically.
    ///
    /// Warning: if you use a custom Josh version, ensure that it works properly!
    #[clap(long)]
    josh_proxy: Option<PathBuf>,

    /// Print executed commands.
    #[clap(long, short = 'v', env = "JOSH_SYNC_VERBOSE")]
    verbose: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    match args.cmd {
        Command::Init => {
            let config = JoshConfig {
                org: "rust-lang".to_string(),
                repo: "<repository-name>".to_string(),
                path: Some("<relative-subtree-path>".to_string()),
                filter: None,
                post_pull: vec![],
                subtree_filter: None,
                filter_version: FilterVersion::latest(),
                pull_mode: PullMode::default(),
                pull_pr: PullRequestConfig::default(),
                push_pr: PullRequestConfig::default(),
            };
            config
                .write(Path::new(DEFAULT_CONFIG_PATH))
                .context("cannot write config")?;
            println!("Created config file at {DEFAULT_CONFIG_PATH}");

            let rust_version_path = config.rust_version_path();
            if !rust_version_path.is_file() {
                std::fs::write(&rust_version_path, "").context("cannot write rust-version file")?;
                println!(
                    "Created empty rust-version file at {}",
                    rust_version_path.display()
                );
            } else {
                println!(
                    "{} already exists, not doing anything with it",
                    rust_version_path.display()
                );
            }
        }
        Command::Pull {
            upstream_repo,
            upstream_commit,
            allow_noop,
            shared,
        } => {
            if allow_noop {
                if !prompt(
                    "WARNING: merging an empty pull can break the state of the subtree, which can only be fixed with a force-push. Do you really want to continue?",
                    true,
                ) {
                    std::process::exit(EXIT_CODE_NOTHING_TO_PULL);
                }
            }

            let ctx = load_context(shared.config_path, shared.rust_version_path)?;
            let josh = get_josh_proxy(shared.josh_proxy, shared.verbose)?;
            let sync = GitSync::new(ctx.clone(), josh, shared.verbose);
            match sync.rustc_pull(upstream_repo, upstream_commit, allow_noop) {
                Ok(result) => {
                    let suffix = ctx
                        .config
                        .pull_pr
                        .suffix
                        .as_deref()
                        .map(|s| format!("\n{s}"))
                        .unwrap_or_default();
                    let description = format!("{}{suffix}", result.merge_commit_message);

                    if !maybe_create_pull_gh_pr(
                        &ctx.config.full_repo_name(),
                        "Rustc pull update",
                        &description,
                    )? {
                        println!(
                            "Now push the current branch to {} (either a fork or the main repo) and create a PR",
                            ctx.config.repo
                        );
                    }
                }
                Err(RustcPullError::NothingToPull) => {
                    eprintln!("Nothing to pull");
                    if !allow_noop {
                        std::process::exit(EXIT_CODE_NOTHING_TO_PULL);
                    }
                }
                Err(RustcPullError::PullFailed(error)) => {
                    eprintln!("Pull failure: {error:?}");
                    if !shared.verbose {
                        eprintln!("Rerun with `-v` to see executed commands");
                    }
                    std::process::exit(1);
                }
            }
        }
        Command::Push {
            username,
            branch,
            shared,
            protocol,
        } => {
            let ctx = load_context(shared.config_path, shared.rust_version_path)?;
            let josh = get_josh_proxy(shared.josh_proxy, shared.verbose)?;
            let sync = GitSync::new(ctx.clone(), josh, shared.verbose);
            let protocol = match protocol {
                GitProtocolCli::Https => GitProtocol::Https,
                GitProtocolCli::Ssh => GitProtocol::Ssh,
            };
            if let Err(error) = sync
                .rustc_push(&username, &branch, protocol)
                .context("cannot perform push")
            {
                if !shared.verbose {
                    eprintln!("Rerun with `-v` to see executed commands");
                }
                return Err(error);
            }

            // Open PR with `subtree update` title to silence the `no-merges` triagebot check
            let title = format!("{} subtree update", ctx.config.repo);
            let head = get_current_head_sha(shared.verbose)?;

            let suffix = ctx
                .config
                .push_pr
                .suffix
                .as_deref()
                .map(|s| format!("\n\n{s}"))
                .unwrap_or_default();
            let merge_msg = format!(
                r#"Subtree update of `{repo}` to https://github.com/{full_repo}/commit/{head}.

Created using https://github.com/rust-lang/josh-sync.{suffix}"#,
                repo = ctx.config.repo,
                full_repo = ctx.config.full_repo_name(),
            );

            if !maybe_create_push_gh_pr(
                &DEFAULT_UPSTREAM_REPO,
                &title,
                &merge_msg,
                &username,
                &branch,
            )? {
                println!(
                    r#"You can create the rustc PR using the following URL:
https://github.com/{DEFAULT_UPSTREAM_REPO}/compare/{username}:{branch}?quick_pull=1&title={}&body={}"#,
                    urlencoding::encode(&title),
                    urlencoding::encode(&merge_msg)
                );
            }
        }
    }

    Ok(())
}

/// Return the latest upstream Rust SHA from which we have previously pulled, if any previous pull has happened.
fn last_pulled_upstream_sha(
    config: &JoshConfig,
    rust_version_path: &Path,
) -> anyhow::Result<Option<String>> {
    if !rust_version_path.is_file() {
        eprintln!(
            "rust-version file at {} does not exist, assuming no previous pull has happened",
            rust_version_path.display()
        );
        return Ok(None);
    }
    let file = std::fs::read_to_string(rust_version_path).map_err(|err| {
        anyhow::anyhow!(
            "cannot read rust-version file at {}: {err:?}",
            rust_version_path.display()
        )
    })?;
    Ok(Some(match config.pull_mode {
        PullMode::Latest => file.trim().to_string(),
        PullMode::Nightly => {
            let toml = file.parse::<Document<_>>().map_err(|err| {
                anyhow::anyhow!(
                    "cannot parse rust-toolchain file as TOML at {}: {err:?}",
                    rust_version_path.display()
                )
            })?;
            let nightly = toml
                .get("toolchain")
                .and_then(|v| v.get("channel"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot find `toolchain.channel` in rust-toolchain file at {}",
                        rust_version_path.display()
                    )
                })?;
            println!("Found previous nightly version {nightly}");

            let nightly_date = nightly.strip_prefix("nightly-").unwrap_or(nightly);
            nightly_date_to_sha(&nightly_date)?
        }
    }))
}

fn load_context(
    config_path: PathBuf,
    rust_version_path: Option<PathBuf>,
) -> anyhow::Result<SyncContext> {
    let config = load_config(&config_path)
        .context("cannot load config. Run the `init` command to initialize it.")?;
    let rust_version_path = rust_version_path.unwrap_or_else(|| config.rust_version_path());
    let last_upstream_sha = last_pulled_upstream_sha(&config, &rust_version_path)?;
    Ok(SyncContext {
        config,
        last_upstream_sha,
        rust_version_path,
    })
}

/// If the user has `gh` installed, and confirms it, open a PR against the subtree repo
/// from the local branch.
fn maybe_create_pull_gh_pr(repo: &str, title: &str, description: &str) -> anyhow::Result<bool> {
    if which::which("gh").is_ok()
        && prompt(
            &format!("Do you want to create a {repo} pull PR using the `gh` tool?"),
            false,
        )
    {
        std::process::Command::new("gh")
            .args(&[
                "pr",
                "create",
                "--title",
                title,
                "--body",
                description,
                "--repo",
                repo,
            ])
            .spawn()?
            .wait()?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// If the user has `gh` installed, and confirms it, open a PR against the upstream repo
/// (rust-lang/rust) from a fork.
fn maybe_create_push_gh_pr(
    upstream_repo: &str,
    title: &str,
    description: &str,
    username: &str,
    branch: &str,
) -> anyhow::Result<bool> {
    if which::which("gh").is_ok()
        && prompt(
            &format!("Do you want to create a {upstream_repo} push PR using the `gh` tool?"),
            false,
        )
    {
        std::process::Command::new("gh")
            .args(&[
                "pr",
                "create",
                "--title",
                title,
                "--body",
                description,
                "--repo",
                upstream_repo,
                "--head",
                &format!("{username}:{branch}"),
            ])
            .spawn()?
            .wait()?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn get_josh_proxy(proxy_path: Option<PathBuf>, verbose: bool) -> anyhow::Result<JoshProxy> {
    match proxy_path {
        Some(path) => {
            println!("Using josh-proxy binary from {}", path.display());
            Ok(JoshProxy::from_path(path))
        }
        None => match try_install_josh_proxy(verbose) {
            Some(proxy) => Ok(proxy),
            None => Err(anyhow::anyhow!("Could not install josh-proxy")),
        },
    }
}
