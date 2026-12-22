#![forbid(unsafe_code)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use argh::FromArgs;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing::Level;

use eventkit_bridge::auth::{Authenticator, HttpJwksSource, Jwks};
use eventkit_bridge::config::{AuthConfig, Config, MailAccount, MailConfig, Place};
use eventkit_bridge::ekctl::{DEFAULT_TIMEOUT, Runner};
use eventkit_bridge::executable::{self, Change, Identity, SWAP_POLL};
use eventkit_bridge::health::HEALTH_INTERVAL;
use eventkit_bridge::mail::script;
use eventkit_bridge::remindctl;
use eventkit_bridge::server::{self, App, Runners, SHUTDOWN_GRACE};
use eventkit_bridge::service::{
    Agent, Housing, Installed, Service, SystemLaunchctl, Uninstalled, UnloadWait,
};

const ANNOUNCE_RETRY: Duration = Duration::from_secs(30);
const JWKS_CACHE_FILE: &str = "jwks-cache.json";

/// Exposes the Mac's calendars over HTTP through ekctl.
#[derive(FromArgs, Debug, PartialEq, Eq)]
struct Cli {
    /// validate the config file and exit
    #[argh(switch)]
    check_config: bool,
    /// print the version and exit
    #[argh(switch)]
    version: bool,
    #[argh(subcommand)]
    command: Option<Command>,
}

#[derive(FromArgs, Debug, PartialEq, Eq)]
#[argh(subcommand)]
enum Command {
    Install(InstallArgs),
    Uninstall(UninstallArgs),
}

/// Write and load the LaunchAgent.
#[derive(FromArgs, Debug, PartialEq, Eq)]
#[argh(subcommand, name = "install")]
struct InstallArgs {}

/// Unload and remove the LaunchAgent, keeping the config.
#[derive(FromArgs, Debug, PartialEq, Eq)]
#[argh(subcommand, name = "uninstall")]
struct UninstallArgs {}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Version,
    CheckConfig,
    Install,
    Uninstall,
    Daemon,
}

impl Cli {
    fn action(&self) -> Result<Action, &'static str> {
        let Cli {
            check_config,
            version,
            command,
        } = self;
        if *version {
            return Ok(Action::Version);
        }
        match (check_config, command) {
            (true, Some(_)) => Err("--check-config cannot be combined with a subcommand"),
            (true, None) => Ok(Action::CheckConfig),
            (false, Some(Command::Install(InstallArgs {}))) => Ok(Action::Install),
            (false, Some(Command::Uninstall(UninstallArgs {}))) => Ok(Action::Uninstall),
            (false, None) => Ok(Action::Daemon),
        }
    }
}

fn main() -> ExitCode {
    let cli: Cli = argh::from_env();
    let action = match cli.action() {
        Ok(action) => action,
        Err(message) => {
            eprintln!("eventkit-bridge: {message}");
            return ExitCode::FAILURE;
        }
    };
    let result = match action {
        Action::Version => {
            println!("eventkit-bridge {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Action::CheckConfig => check_config(),
        Action::Install => install(),
        Action::Uninstall => uninstall(),
        Action::Daemon => run_daemon(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("eventkit-bridge: {message}");
            ExitCode::FAILURE
        }
    }
}

fn load_config() -> Result<(PathBuf, Config), String> {
    let path = Config::default_path().map_err(|err| err.to_string())?;
    let config = Config::load(&path).map_err(|err| format!("{}: {err}", path.display()))?;
    Ok((path, config))
}

fn check_config() -> Result<(), String> {
    let (path, config) = load_config()?;
    print!("{}", describe(&path, &config));
    Ok(())
}

fn run_daemon() -> Result<(), String> {
    let (path, config) = load_config()?;
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .init();
    let executable = resolve_executable()?;
    let identity = Identity::of(&executable)
        .map_err(|err| format!("cannot stat {}: {err}", executable.display()))?;
    let calendars = Runner::new(config.ekctl_path(&executable), DEFAULT_TIMEOUT);
    let reminders = remindctl::Runner::new(
        config.remindctl_path(&executable),
        DEFAULT_TIMEOUT,
        calendars.lock(),
    );
    let runners = Runners {
        calendars,
        reminders,
        mail: script::Runner::new(PathBuf::from(script::OSASCRIPT), script::DEADLINE),
    };
    let auth = authenticator(&path, &config);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start the runtime: {err}"))?;
    let shutdown = shutdown(executable, identity);
    runtime.block_on(daemon(
        Setup {
            config,
            runners,
            auth,
        },
        shutdown,
    ))
}

fn authenticator(config_path: &Path, config: &Config) -> Arc<Authenticator> {
    let auth = &config.auth;
    let AuthConfig {
        issuer,
        audience,
        jwks_url,
        scope_prefix,
    } = auth;
    tracing::info!(issuer, audience, scope_prefix, "auth provider");
    let source = Arc::new(HttpJwksSource::new(jwks_url.clone()));
    let jwks = Jwks::new(source, config_path.with_file_name(JWKS_CACHE_FILE));
    Arc::new(Authenticator::new(auth, Arc::new(jwks)))
}

fn resolve_executable() -> Result<PathBuf, String> {
    executable::canonical().map_err(|err| format!("cannot resolve the running executable: {err}"))
}

struct Setup {
    config: Config,
    runners: Runners,
    auth: Arc<Authenticator>,
}

async fn daemon(
    setup: Setup,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let Setup {
        config,
        runners,
        auth,
    } = setup;
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(|err| format!("cannot listen on {}: {err}", config.listen))?;
    tracing::info!(listen = %config.listen, version = env!("CARGO_PKG_VERSION"), "listening");
    let refresher = tokio::spawn(Arc::clone(auth.jwks()).run_refresh());
    let app = Arc::new(App::new(&config, runners, auth));
    let announcer = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.announce_calendars(ANNOUNCE_RETRY).await;
            app.announce_lists(ANNOUNCE_RETRY).await;
        })
    };
    let mail_announcer = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.announce_mail(ANNOUNCE_RETRY).await;
        })
    };
    let health = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.run_health(HEALTH_INTERVAL).await;
        })
    };
    let result = server::serve(
        listener,
        app,
        server::Shutdown {
            signal: shutdown,
            grace: SHUTDOWN_GRACE,
        },
    )
    .await;
    announcer.abort();
    mail_announcer.abort();
    health.abort();
    refresher.abort();
    result.map_err(|err| format!("server failed: {err}"))?;
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown(executable: PathBuf, identity: Identity) {
    tokio::select! {
        () = shutdown_signal() => {}
        change = executable::changed(executable, identity, SWAP_POLL) => match change {
            Change::Replaced => tracing::info!("executable replaced, shutting down"),
            Change::Removed => tracing::info!("executable removed, shutting down"),
        },
    }
}

async fn shutdown_signal() {
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(terminate) => terminate,
        Err(err) => {
            tracing::warn!(error = %err, "cannot watch SIGTERM");
            if let Err(err) = tokio::signal::ctrl_c().await {
                tracing::warn!(error = %err, "cannot watch SIGINT");
                std::future::pending::<()>().await;
            }
            return;
        }
    };
    tokio::select! {
        _ = terminate.recv() => tracing::info!("SIGTERM received, shutting down"),
        _ = tokio::signal::ctrl_c() => tracing::info!("SIGINT received, shutting down"),
    }
}

fn install() -> Result<(), String> {
    load_config()?;
    let binary = resolve_executable()?;
    let service = service()?;
    let installed = block_on(service.install(&binary))?.map_err(|err| err.to_string())?;
    print!("{}", describe_install(&installed));
    Ok(())
}

fn uninstall() -> Result<(), String> {
    let service = service()?;
    let uninstalled = block_on(service.uninstall())?.map_err(|err| err.to_string())?;
    match uninstalled {
        Uninstalled::Removed => println!("LaunchAgent removed; the config is kept"),
        Uninstalled::NothingInstalled => println!("no LaunchAgent installed"),
    }
    Ok(())
}

fn service() -> Result<Service<SystemLaunchctl>, String> {
    let agent = Agent::current().map_err(|err| err.to_string())?;
    Ok(Service::new(
        SystemLaunchctl::new(),
        agent,
        UnloadWait::default(),
    ))
}

fn block_on<T>(future: impl Future<Output = T>) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot start the runtime: {err}"))?;
    Ok(runtime.block_on(future))
}

fn describe_install(installed: &Installed) -> String {
    let Installed {
        plist,
        program,
        housing,
    } = installed;
    let mut out = format!(
        "LaunchAgent installed: {}\nprogram: {}\n",
        plist.display(),
        program.display()
    );
    match housing {
        Housing::AppBundle => {}
        Housing::Loose => out.push_str(
            "warning: the program is not inside an .app bundle; the Calendars, Reminders and Full Disk Access permissions will not survive an upgrade\n",
        ),
    }
    out
}

fn describe(path: &Path, config: &Config) -> String {
    let Config {
        listen,
        hosts,
        read_calendars,
        write_calendars,
        ekctl: _,
        read_lists,
        write_lists,
        places,
        remindctl: _,
        mail,
        auth,
    } = config;
    let (ekctl, remindctl) = match executable::canonical() {
        Ok(executable) => (
            config.ekctl_path(&executable).display().to_string(),
            config.remindctl_path(&executable).display().to_string(),
        ),
        Err(err) => (format!("unknown ({err})"), format!("unknown ({err})")),
    };
    let mut out = format!("config ok: {}\nlisten: {listen}\n", path.display());
    for host in hosts {
        out.push_str(&format!("host: {}\n", host.as_str()));
    }
    if read_calendars.is_empty() {
        out.push_str("read_calendars: none (unconfigured)\n");
    }
    for id in config.readable_calendars() {
        out.push_str(&format!("readable: {id}\n"));
    }
    if write_calendars.is_empty() {
        out.push_str("write_calendars: none (writes refused)\n");
    }
    for id in write_calendars {
        out.push_str(&format!("writable: {id}\n"));
    }
    out.push_str(&format!("ekctl: {ekctl}\n"));
    if read_lists.is_empty() && write_lists.is_empty() {
        out.push_str("read_lists: none (reminders off)\n");
    }
    for id in config.readable_lists() {
        out.push_str(&format!("readable list: {id}\n"));
    }
    if write_lists.is_empty() {
        out.push_str("write_lists: none (reminder writes refused)\n");
    }
    for id in write_lists {
        out.push_str(&format!("writable list: {id}\n"));
    }
    for Place {
        name,
        address: _,
        radius,
    } in places
    {
        out.push_str(&format!("place: {name} (radius {radius} m)\n"));
    }
    out.push_str(&format!("remindctl: {remindctl}\n"));
    match mail {
        None => out.push_str("mail: off\n"),
        Some(mail) => out.push_str(&describe_mail(mail)),
    }
    out.push_str(&describe_auth(auth));
    out
}

fn describe_auth(auth: &AuthConfig) -> String {
    let AuthConfig {
        issuer,
        audience,
        jwks_url,
        scope_prefix,
    } = auth;
    format!(
        "auth issuer: {issuer}\nauth audience: {audience}\nauth jwks_url: {jwks_url}\nauth scope_prefix: {scope_prefix:?}\n"
    )
}

fn describe_mail(mail: &MailConfig) -> String {
    let MailConfig {
        accounts,
        exclude_mailboxes,
        no_move_mailboxes,
        root,
    } = mail;
    let mut out = String::from("mail: on\n");
    if accounts.is_empty() {
        out.push_str("mail accounts: none (every account invisible)\n");
    }
    for MailAccount { id, name } in accounts {
        out.push_str(&format!("mail account: {name} ({id})\n"));
    }
    if exclude_mailboxes.is_empty() {
        out.push_str("mail excluded mailboxes: none\n");
    }
    for path in exclude_mailboxes {
        out.push_str(&format!("mail excluded mailbox: {path}\n"));
    }
    if no_move_mailboxes.is_empty() {
        out.push_str("mail no-move mailboxes: none\n");
    }
    for path in no_move_mailboxes {
        out.push_str(&format!("mail no-move mailbox: {path}\n"));
    }
    match root {
        Some(root) => out.push_str(&format!("mail root: {}\n", root.display())),
        None => out
            .push_str("mail root: the highest ~/Library/Mail/V<n> with MailData/Envelope Index\n"),
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use eventkit_bridge::auth::{FetchError, JwksSource};

    use super::*;

    const AUTH: &str = "[auth]\nissuer = \"https://auth.example.com\"\naudience = \"https://eventkit-bridge\"\njwks_url = \"https://auth.example.com/jwks.json\"\n";

    fn with_test_auth(text: &str) -> Result<Config, eventkit_bridge::config::ConfigError> {
        Config::from_toml(&format!("{text}\n{AUTH}"))
    }

    fn parse(args: &[&str]) -> Result<Cli, argh::EarlyExit> {
        Cli::from_args(&["eventkit-bridge"], args)
    }

    #[test]
    fn no_arguments_runs_daemon() {
        assert_eq!(parse(&[]).unwrap().action(), Ok(Action::Daemon));
    }

    #[test]
    fn version_switch() {
        assert_eq!(parse(&["--version"]).unwrap().action(), Ok(Action::Version));
    }

    #[test]
    fn check_config_switch() {
        assert_eq!(
            parse(&["--check-config"]).unwrap().action(),
            Ok(Action::CheckConfig)
        );
    }

    #[test]
    fn install_subcommand() {
        assert_eq!(parse(&["install"]).unwrap().action(), Ok(Action::Install));
    }

    #[test]
    fn uninstall_subcommand() {
        assert_eq!(
            parse(&["uninstall"]).unwrap().action(),
            Ok(Action::Uninstall)
        );
    }

    #[test]
    fn check_config_with_subcommand_is_rejected() {
        assert!(
            parse(&["--check-config", "install"])
                .unwrap()
                .action()
                .is_err()
        );
    }

    #[test]
    fn unknown_argument_is_rejected() {
        assert!(parse(&["--listen"]).is_err());
        assert!(parse(&["serve"]).is_err());
    }

    #[test]
    fn describe_install_in_bundle() {
        let installed = Installed {
            plist: PathBuf::from(
                "/Users/me/Library/LaunchAgents/dev.pkarpovich.eventkit-bridge.plist",
            ),
            program: PathBuf::from(
                "/Applications/EventKitBridge.app/Contents/MacOS/eventkit-bridge",
            ),
            housing: Housing::AppBundle,
        };
        assert_eq!(
            describe_install(&installed),
            "LaunchAgent installed: /Users/me/Library/LaunchAgents/dev.pkarpovich.eventkit-bridge.plist\nprogram: /Applications/EventKitBridge.app/Contents/MacOS/eventkit-bridge\n"
        );
    }

    #[test]
    fn describe_install_loose_warns() {
        let installed = Installed {
            plist: PathBuf::from(
                "/Users/me/Library/LaunchAgents/dev.pkarpovich.eventkit-bridge.plist",
            ),
            program: PathBuf::from("/Users/me/src/target/release/eventkit-bridge"),
            housing: Housing::Loose,
        };
        let text = describe_install(&installed);
        assert!(text.contains("program: /Users/me/src/target/release/eventkit-bridge\n"));
        assert!(text.contains("warning: the program is not inside an .app bundle"));
    }

    #[test]
    fn describe_unconfigured() {
        let config = with_test_auth(r#"listen = "127.0.0.1:8790""#).unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.starts_with("config ok: /tmp/config.toml\nlisten: 127.0.0.1:8790\n"));
        assert!(text.contains("read_calendars: none (unconfigured)\n"));
        assert!(text.contains("write_calendars: none (writes refused)\n"));
        assert!(text.contains("read_lists: none (reminders off)\n"));
        assert!(text.contains("write_lists: none (reminder writes refused)\n"));
        assert!(!text.contains("place:"));
    }

    #[test]
    fn describe_configured() {
        let config = with_test_auth(
            r#"
            listen = "127.0.0.1:8790"
            hosts = ["mac.example.ts.net"]
            read_calendars = ["READ"]
            write_calendars = ["WRITE"]
            ekctl = "/opt/ekctl"
            "#,
        )
        .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.contains("listen: 127.0.0.1:8790\nhost: mac.example.ts.net\n"));
        assert!(text.contains("readable: READ\nreadable: WRITE\n"));
        assert!(text.contains("writable: WRITE\n"));
        assert!(text.contains("ekctl: /opt/ekctl\n"));
        assert!(!text.contains("unconfigured"));
    }

    #[test]
    fn describe_reminders() {
        let config = with_test_auth(
            r#"
            listen = "127.0.0.1:8790"
            read_lists = ["4F7D9489-A78F-4369-A951-213207DCFEE3"]
            write_lists = ["8C1E2A44-0D6B-4F7E-9C11-5B2F3A9E7D10"]
            remindctl = "/opt/remindctl"

            [places]
            shop = { address = "1 Market Street, Springfield", radius = 150 }
            home = { address = "2 Elm Street, Springfield" }
            "#,
        )
        .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.contains(
            "readable list: 4F7D9489-A78F-4369-A951-213207DCFEE3\nreadable list: 8C1E2A44-0D6B-4F7E-9C11-5B2F3A9E7D10\n"
        ));
        assert!(text.contains("writable list: 8C1E2A44-0D6B-4F7E-9C11-5B2F3A9E7D10\n"));
        assert!(text.contains("place: home (radius 100 m)\nplace: shop (radius 150 m)\n"));
        assert!(text.contains("remindctl: /opt/remindctl\n"));
        assert!(!text.contains("Street"), "{text}");
        assert!(!text.contains("Springfield"), "{text}");
        assert!(!text.contains("reminders off"), "{text}");
        assert!(!text.contains("reminder writes refused"), "{text}");
    }

    #[test]
    fn describe_mail_off() {
        let config = with_test_auth(r#"listen = "127.0.0.1:8790""#).unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.contains("mail: off\n"), "{text}");
    }

    #[test]
    fn describe_always_ends_with_auth() {
        let config = with_test_auth(r#"listen = "127.0.0.1:8790""#).unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(
            text.contains("mail: off\nauth issuer: https://auth.example.com\n"),
            "{text}"
        );
        assert!(!text.contains("auth: o"), "{text}");
    }

    #[test]
    fn describe_auth_on() {
        let config = Config::from_toml(
            r#"
            listen = "127.0.0.1:8790"

            [auth]
            issuer = "https://auth.example.com"
            audience = "https://eventkit-bridge"
            jwks_url = "https://auth.example.com/jwks.json"
            "#,
        )
        .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(
            text.ends_with(
                "mail: off\nauth issuer: https://auth.example.com\nauth audience: https://eventkit-bridge\nauth jwks_url: https://auth.example.com/jwks.json\nauth scope_prefix: \"bridge:\"\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn describe_auth_empty_scope_prefix() {
        let config = Config::from_toml(
            r#"
            listen = "127.0.0.1:8790"

            [auth]
            issuer = "https://auth.example.com"
            audience = "https://eventkit-bridge"
            jwks_url = "https://auth.example.com/jwks.json"
            scope_prefix = ""
            "#,
        )
        .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(
            text.ends_with(
                "auth jwks_url: https://auth.example.com/jwks.json\nauth scope_prefix: \"\"\n"
            ),
            "{text}"
        );
    }

    fn auth_config() -> Config {
        Config::from_toml(
            "listen = \"127.0.0.1:8790\"\n[auth]\nissuer = \"https://auth.example.com\"\naudience = \"https://eventkit-bridge\"\njwks_url = \"https://auth.example.com/jwks.json\"\n",
        )
        .unwrap()
    }

    #[test]
    fn authenticator_loads_the_cache_beside_the_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("jwks-cache.json"),
            r#"{"fetched_at": 1, "jwks": {"keys": [{"kty": "RSA", "kid": "key-1", "n": "AQAB", "e": "AQAB"}]}}"#,
        )
        .unwrap();

        let auth = authenticator(&dir.path().join("config.toml"), &auth_config());

        assert_eq!(auth.jwks().key_count(), 1);
    }

    #[test]
    fn authenticator_without_a_cache_starts_empty() {
        let dir = tempfile::tempdir().unwrap();

        let auth = authenticator(&dir.path().join("config.toml"), &auth_config());

        assert_eq!(auth.jwks().key_count(), 0);
        assert_eq!(auth.jwks().age(), None);
    }

    #[test]
    fn describe_mail_defaults() {
        let config = with_test_auth("listen = \"127.0.0.1:8790\"\n[mail]\n").unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.contains("mail: on\n"), "{text}");
        assert!(
            text.contains("mail accounts: none (every account invisible)\n"),
            "{text}"
        );
        assert!(
            text.contains("mail excluded mailbox: Trash\nmail excluded mailbox: Deleted Items\nmail excluded mailbox: Deleted Messages\n"),
            "{text}"
        );
        assert!(
            text.contains("mail excluded mailbox: [Gmail]/Spam\n"),
            "{text}"
        );
        assert!(
            text.ends_with(
                "mail root: the highest ~/Library/Mail/V<n> with MailData/Envelope Index\nauth issuer: https://auth.example.com\nauth audience: https://eventkit-bridge\nauth jwks_url: https://auth.example.com/jwks.json\nauth scope_prefix: \"bridge:\"\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn describe_mail_configured() {
        let config = with_test_auth(
            r#"
            listen = "127.0.0.1:8790"

            [mail]
            exclude_mailboxes = ["Archive"]
            no_move_mailboxes = ["Junk"]
            root = "/tmp/Mail/V10"

            [mail.accounts]
            "8c1e2a44-0d6b-4f7e-9c11-5b2f3a9e7d10" = "main"
            "4F7D9489-A78F-4369-A951-213207DCFEE3" = "gmail"
            "#,
        )
        .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(
            text.contains(
                "mail: on\nmail account: gmail (4F7D9489-A78F-4369-A951-213207DCFEE3)\nmail account: main (8C1E2A44-0D6B-4F7E-9C11-5B2F3A9E7D10)\nmail excluded mailbox: Archive\nmail no-move mailbox: Junk\nmail root: /tmp/Mail/V10\n"
            ),
            "{text}"
        );
        assert!(!text.contains("Trash"), "{text}");
        assert!(!text.contains("invisible"), "{text}");
    }

    #[test]
    fn describe_mail_without_exclusions() {
        let config =
            with_test_auth("listen = \"127.0.0.1:8790\"\n[mail]\nexclude_mailboxes = []\n")
                .unwrap();
        let text = describe(Path::new("/tmp/config.toml"), &config);
        assert!(text.contains("mail excluded mailboxes: none\n"), "{text}");
        assert!(text.contains("mail no-move mailboxes: none\n"), "{text}");
    }

    fn missing_runners(dir: &Path) -> Runners {
        let calendars = Runner::new(dir.join("ekctl"), DEFAULT_TIMEOUT);
        let reminders =
            remindctl::Runner::new(dir.join("remindctl"), DEFAULT_TIMEOUT, calendars.lock());
        Runners {
            calendars,
            reminders,
            mail: script::Runner::new(dir.join("osascript"), script::DEADLINE),
        }
    }

    #[tokio::test]
    async fn daemon_fails_when_listen_cannot_be_bound() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = taken.local_addr().unwrap();
        let config = with_test_auth(&format!("listen = \"{listen}\"")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let auth = authenticator(&dir.path().join("config.toml"), &config);
        let setup = Setup {
            config,
            runners: missing_runners(dir.path()),
            auth,
        };
        let result = daemon(setup, std::future::pending()).await;
        let Err(message) = result else {
            panic!("the daemon started on an address in use");
        };
        assert!(
            message.starts_with(&format!("cannot listen on {listen}: ")),
            "{message}"
        );
    }

    #[derive(Default)]
    struct CountingSource(AtomicUsize);

    impl JwksSource for CountingSource {
        fn fetch(&self) -> Result<Vec<u8>, FetchError> {
            let Self(calls) = self;
            calls.fetch_add(1, Ordering::SeqCst);
            Err(FetchError::Transport)
        }
    }

    async fn until(done: impl Fn() -> bool) {
        let deadline = Duration::from_secs(5);
        let start = std::time::Instant::now();
        while start.elapsed() < deadline {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition not reached within {deadline:?}");
    }

    #[tokio::test]
    async fn daemon_runs_the_jwks_refresh_until_shutdown() {
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = free.local_addr().unwrap();
        drop(free);
        let config = Config::from_toml(&format!(
            "listen = \"{listen}\"\n[auth]\nissuer = \"https://auth.example.com\"\naudience = \"https://eventkit-bridge\"\njwks_url = \"https://auth.example.com/jwks.json\"\n"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = Arc::new(CountingSource::default());
        let jwks = Arc::new(Jwks::new(
            Arc::clone(&source) as Arc<dyn JwksSource>,
            dir.path().join(JWKS_CACHE_FILE),
        ));
        let table = config.auth.clone();
        let setup = Setup {
            config,
            runners: missing_runners(dir.path()),
            auth: Arc::new(Authenticator::new(&table, Arc::clone(&jwks))),
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let driver = async {
            until(|| source.0.load(Ordering::SeqCst) == 1).await;
            stop.send(()).unwrap();
        };

        let (result, ()) = tokio::join!(
            daemon(setup, async move {
                stopped.await.ok();
            }),
            driver
        );

        result.unwrap();
        until(|| Arc::strong_count(&jwks) == 1).await;
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_follows_a_removed_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eventkit-bridge");
        std::fs::write(&path, "binary").unwrap();
        let identity = Identity::of(&path).unwrap();
        let stopping = tokio::spawn(shutdown(path.clone(), identity));
        std::fs::remove_file(&path).unwrap();
        tokio::time::timeout(SWAP_POLL * 3, stopping)
            .await
            .expect("the daemon kept running without its executable")
            .unwrap();
    }
}
