use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use crate::auth::Jwks;
use crate::config::Config;
use crate::ekctl::{self, EkctlError};
use crate::mail::store::{MailProblem, MailStatus, MailStore};
use crate::policy::Policy;
use crate::remindctl::{self, RemindctlError};
use crate::reminders_model::RcStatus;

/// The pause between two background health checks.
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(120);

/// How old a passed check may be before the bridge reports itself degraded.
pub const HEALTH_MAX_AGE: Duration = Duration::from_secs(600);

/// Why the bridge reports itself degraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DegradedReason {
    /// `read_calendars` is empty.
    #[serde(rename = "unconfigured")]
    Unconfigured,
    /// `ekctl` or `remindctl` ran past its deadline and no check passed within the allowed age.
    #[serde(rename = "timeout")]
    Timeout,
    /// `ekctl list calendars` failed, as it does without the calendar permission.
    #[serde(rename = "ekctl failed")]
    EkctlFailed,
    /// A configured calendar id no longer exists.
    #[serde(rename = "calendar missing")]
    CalendarMissing,
    /// `remindctl status` reports that the app may not use reminders.
    #[serde(rename = "reminders access missing")]
    RemindersAccessMissing,
    /// `remindctl` failed for another reason.
    #[serde(rename = "remindctl failed")]
    RemindctlFailed,
    /// The Envelope Index cannot be opened or read, as without Full Disk Access.
    #[serde(rename = "mail no access")]
    MailNoAccess,
    /// A table or column the bridge reads from the Envelope Index is missing.
    #[serde(rename = "mail schema changed")]
    MailSchemaChanged,
    /// A configured mail account has no mailboxes.
    #[serde(rename = "mail account missing")]
    MailAccountMissing,
    /// No signing key is loaded, from neither the provider nor the cache file.
    #[serde(rename = "auth jwks unavailable")]
    AuthJwksUnavailable,
}

/// The signing keys behind the bearer-token check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthStatus {
    /// How many usable keys are loaded.
    pub jwks_keys: usize,
    /// Seconds since the loaded keys were fetched, `None` when none are loaded.
    pub jwks_age_s: Option<u64>,
}

impl AuthStatus {
    /// The current state of `jwks`.
    pub fn of(jwks: &Jwks) -> Self {
        Self {
            jwks_keys: jwks.key_count(),
            jwks_age_s: jwks.age(),
        }
    }
}

/// The result of a health check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Every readable calendar exists.
    Ok {
        /// How many readable calendars exist.
        calendars: usize,
        /// How many readable reminder lists exist, `None` when none are configured.
        lists: Option<usize>,
        /// The mail store, `None` when `[mail]` is absent.
        mail: Option<MailStatus>,
        /// The bearer-token keys.
        auth: AuthStatus,
    },
    /// The bridge cannot serve reads as configured.
    Degraded(DegradedReason),
}

/// A health result as `/healthz` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// The result.
    pub health: Health,
    /// Seconds since the check behind `health` started.
    pub checked_age_s: u64,
}

impl IntoResponse for Report {
    fn into_response(self) -> Response {
        let Self {
            health,
            checked_age_s,
        } = self;
        match health {
            Health::Ok {
                calendars,
                lists,
                mail,
                auth,
            } => {
                let mut body = json!({
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "checked_age_s": checked_age_s,
                    "calendars": calendars,
                });
                if let Some(lists) = lists {
                    body["lists"] = json!(lists);
                }
                if let Some(MailStatus {
                    accounts,
                    newest_message_age_s,
                }) = mail
                {
                    body["mail_accounts"] = json!(accounts);
                    body["newest_message_age_s"] = json!(newest_message_age_s);
                }
                let AuthStatus {
                    jwks_keys,
                    jwks_age_s,
                } = auth;
                body["auth"] = json!({"jwks_keys": jwks_keys, "jwks_age_s": jwks_age_s});
                (StatusCode::OK, Json(body)).into_response()
            }
            Health::Degraded(reason) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "degraded", "reason": reason})),
            )
                .into_response(),
        }
    }
}

/// What a health check runs and checks against.
#[derive(Debug, Clone, Copy)]
pub struct Probe<'a> {
    /// The `ekctl` runner.
    pub calendars: &'a ekctl::Runner,
    /// The `remindctl` runner, used only when reminder lists are configured.
    pub reminders: &'a remindctl::Runner,
    /// The policy naming the readable calendars and lists.
    pub policy: &'a Policy,
    /// The mail store, `None` when `[mail]` is absent.
    pub mail: Option<&'a Arc<MailStore>>,
    /// The bearer-token keys as they are now.
    pub auth: AuthStatus,
}

#[derive(Debug, Clone, Copy)]
struct Checked {
    at: DateTime<Utc>,
    health: Health,
}

impl Checked {
    fn report(self, max_age: Duration) -> Report {
        let age = (Utc::now() - self.at).to_std().unwrap_or_default();
        let health = match self.health {
            Health::Ok { .. } if age > max_age => Health::Degraded(DegradedReason::Timeout),
            health => health,
        };
        Report {
            health,
            checked_age_s: age.as_secs(),
        }
    }
}

/// Keeps the last result of `ekctl list calendars`, `remindctl status` and `list` when
/// reminder lists are configured, and the mail store check when `[mail]` is present.
/// Ages are wall-clock time, so a result from before the Mac slept is old after it wakes.
#[derive(Debug)]
pub struct HealthCheck {
    configured: bool,
    max_age: Duration,
    last: watch::Sender<Option<Checked>>,
    running: Mutex<()>,
}

impl HealthCheck {
    /// A check for `config` that trusts a passed check for `max_age`.
    pub fn new(config: &Config, max_age: Duration) -> Self {
        Self {
            configured: !config.read_calendars.is_empty(),
            max_age,
            last: watch::Sender::new(None),
            running: Mutex::new(()),
        }
    }

    /// The last result, without running anything. Only a call that comes before the first
    /// result waits for a check. The bearer-token keys are checked on every call.
    pub async fn check(&self, probe: Probe<'_>) -> Report {
        if !self.configured {
            return Report {
                health: Health::Degraded(DegradedReason::Unconfigured),
                checked_age_s: 0,
            };
        }
        let checked = match self.last() {
            Some(checked) => checked,
            None => self.first(probe).await,
        };
        let Report {
            health,
            checked_age_s,
        } = checked.report(self.max_age);
        Report {
            health: with_auth(health, probe.auth),
            checked_age_s,
        }
    }

    /// Runs a check and keeps its result. A timeout never replaces an earlier result.
    pub async fn refresh(&self, probe: Probe<'_>) {
        if !self.configured {
            return;
        }
        let _running = self.running.lock().await;
        self.run(probe).await;
    }

    async fn first(&self, probe: Probe<'_>) -> Checked {
        let _running = self.running.lock().await;
        match self.last() {
            Some(checked) => checked,
            None => self.run(probe).await,
        }
    }

    async fn run(&self, probe: Probe<'_>) -> Checked {
        let at = Utc::now();
        let started = Instant::now();
        let health = run_probe(probe).await;
        let duration_ms = started.elapsed().as_millis();
        match health {
            Health::Ok { .. } => tracing::info!(duration_ms, "health check passed"),
            Health::Degraded(reason) => {
                tracing::warn!(?reason, duration_ms, "health check failed");
            }
        }
        if health == Health::Degraded(DegradedReason::Timeout)
            && let Some(checked) = self.last()
        {
            return checked;
        }
        let checked = Checked { at, health };
        self.last.send_replace(Some(checked));
        checked
    }

    fn last(&self) -> Option<Checked> {
        *self.last.borrow()
    }
}

fn with_auth(health: Health, auth: AuthStatus) -> Health {
    let Health::Ok {
        calendars,
        lists,
        mail,
        auth: _,
    } = health
    else {
        return health;
    };
    if auth.jwks_keys == 0 {
        return Health::Degraded(DegradedReason::AuthJwksUnavailable);
    }
    Health::Ok {
        calendars,
        lists,
        mail,
        auth,
    }
}

async fn run_probe(probe: Probe<'_>) -> Health {
    match probe_all(probe).await {
        Ok(health) => health,
        Err(reason) => Health::Degraded(reason),
    }
}

async fn probe_all(probe: Probe<'_>) -> Result<Health, DegradedReason> {
    let Probe {
        calendars,
        reminders,
        policy,
        mail,
        auth,
    } = probe;
    let listed = match calendars.session().await.list_calendars().await {
        Ok(listed) => listed,
        Err(err) => return Err(failure_reason(&err)),
    };
    let existing = policy.filter_calendars(listed).len();
    if existing < policy.default_read_set().len() {
        return Err(DegradedReason::CalendarMissing);
    }
    let lists = match policy.any_readable_list() {
        true => Some(probe_lists(reminders, policy).await?),
        false => None,
    };
    let mail = match mail {
        Some(store) => Some(probe_mail(store).await?),
        None => None,
    };
    Ok(Health::Ok {
        calendars: existing,
        lists,
        mail,
        auth,
    })
}

async fn probe_mail(store: &Arc<MailStore>) -> Result<MailStatus, DegradedReason> {
    let store = Arc::clone(store);
    let status = tokio::task::spawn_blocking(move || store.status(Utc::now())).await;
    match status {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(problem)) => Err(mail_reason(problem)),
        Err(err) => {
            tracing::warn!(error = %err, "the mail check did not finish");
            Err(DegradedReason::MailNoAccess)
        }
    }
}

fn mail_reason(problem: MailProblem) -> DegradedReason {
    match problem {
        MailProblem::NoAccess => DegradedReason::MailNoAccess,
        MailProblem::SchemaChanged => DegradedReason::MailSchemaChanged,
        MailProblem::AccountMissing => DegradedReason::MailAccountMissing,
    }
}

async fn probe_lists(runner: &remindctl::Runner, policy: &Policy) -> Result<usize, DegradedReason> {
    let session = runner.session().await;
    let RcStatus {
        authorized,
        status: _,
    } = session
        .status()
        .await
        .map_err(|err| remindctl_reason(&err))?;
    if !authorized {
        return Err(DegradedReason::RemindersAccessMissing);
    }
    let lists = session.list().await.map_err(|err| remindctl_reason(&err))?;
    Ok(policy.filter_lists(lists).len())
}

fn remindctl_reason(err: &RemindctlError) -> DegradedReason {
    match err {
        RemindctlError::Timeout => DegradedReason::Timeout,
        RemindctlError::Spawn(_)
        | RemindctlError::Io(_)
        | RemindctlError::OutputTooLarge
        | RemindctlError::NotFound(_)
        | RemindctlError::ListNotFound(_)
        | RemindctlError::Exit { code: _, reason: _ }
        | RemindctlError::UnexpectedOutput => DegradedReason::RemindctlFailed,
    }
}

fn failure_reason(err: &EkctlError) -> DegradedReason {
    match err {
        EkctlError::Timeout => DegradedReason::Timeout,
        EkctlError::Spawn(_)
        | EkctlError::Io(_)
        | EkctlError::OutputTooLarge
        | EkctlError::Exit { code: _, reason: _ }
        | EkctlError::NotFound(_)
        | EkctlError::Reported(_)
        | EkctlError::UnexpectedOutput => DegradedReason::EkctlFailed,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::config::MAIL_INDEX_RELATIVE_PATH;
    use crate::ekctl::Runner;
    use crate::fake_ekctl::{Fake, fixture};
    use crate::mail::fixture::Fixture as MailFixture;
    use crate::subprocess::StoreLock;

    const READ_ID: &str = "4F7D9489-A78F-4369-A951-213207DCFEE3";
    const WRITE_ID: &str = "8C1E2A44-0D6B-4F7E-9C11-5B2F3A9E7D10";
    const MISSING_ID: &str = "11111111-2222-3333-4444-555555555555";
    const ABSENT_LIST: &str = "99999999-2222-3333-4444-555555555555";
    const KEYS: AuthStatus = AuthStatus {
        jwks_keys: 1,
        jwks_age_s: Some(0),
    };

    fn config(read: &[&str], write: Option<&str>) -> Config {
        let mut toml = String::from("listen = \"127.0.0.1:8790\"\nread_calendars = [");
        for id in read {
            toml.push_str(&format!("\"{id}\","));
        }
        toml.push_str("]\n");
        if let Some(write) = write {
            toml.push_str(&format!("write_calendars = [\"{write}\"]\n"));
        }
        crate::config::with_test_auth(&toml).unwrap()
    }

    fn with_lists(read_lists: &[&str]) -> Config {
        let mut toml = format!(
            "listen = \"127.0.0.1:8790\"\nread_calendars = [\"{READ_ID}\"]\nwrite_lists = [\"{WRITE_ID}\"]\nread_lists = ["
        );
        for id in read_lists {
            toml.push_str(&format!("\"{id}\","));
        }
        toml.push_str("]\n");
        crate::config::with_test_auth(&toml).unwrap()
    }

    fn counting(delay: &str) -> Fake {
        Fake::new(&format!(
            "echo call >> \"$LOG\"\nsleep {delay}\ncat '{}'",
            fixture("list_calendars.json").display()
        ))
    }

    fn reminders_fake(status: &str) -> Fake {
        Fake::new(&format!(
            "echo \"$1\" >> \"$LOG\"\ncase \"$1\" in\n  status) echo '{status}' ;;\n  list) if [ \"$2\" = calendars ]; then cat '{}'; else cat '{}'; fi ;;\nesac",
            fixture("list_calendars.json").display(),
            fixture("remindctl_list.json").display()
        ))
    }

    fn absent_remindctl(calendars: &Runner) -> remindctl::Runner {
        remindctl::Runner::new(
            Path::new("/nonexistent/remindctl").to_path_buf(),
            Duration::from_secs(5),
            calendars.lock(),
        )
    }

    async fn check_with(config: &Config, calendars: &Runner) -> Health {
        let reminders = absent_remindctl(calendars);
        HealthCheck::new(config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars,
                reminders: &reminders,
                policy: &Policy::new(config),
                mail: None,
                auth: KEYS,
            })
            .await
            .health
    }

    async fn check(config: &Config, fake: &Fake) -> Health {
        check_with(config, &fake.runner()).await
    }

    async fn check_reminders(config: &Config, fake: &Fake) -> Health {
        let calendars = fake.runner();
        let reminders = fake.remindctl_runner(calendars.lock());
        HealthCheck::new(config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars: &calendars,
                reminders: &reminders,
                policy: &Policy::new(config),
                mail: None,
                auth: KEYS,
            })
            .await
            .health
    }

    #[tokio::test]
    async fn ok_counts_readable_calendars() {
        let config = config(&[READ_ID], Some(WRITE_ID));
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check(&config, &fake).await,
            Health::Ok {
                calendars: 2,
                lists: None,
                mail: None,
                auth: KEYS,
            }
        );
    }

    #[tokio::test]
    async fn unconfigured_without_running_ekctl() {
        let config = config(&[], Some(WRITE_ID));
        let fake = counting("0");
        assert_eq!(
            check(&config, &fake).await,
            Health::Degraded(DegradedReason::Unconfigured)
        );
        assert_eq!(fake.log(), "");
    }

    #[tokio::test]
    async fn timeout() {
        let config = config(&[READ_ID], None);
        let fake = counting("2");
        let health = check_with(
            &config,
            &fake.runner_with_timeout(Duration::from_millis(200)),
        )
        .await;
        assert_eq!(health, Health::Degraded(DegradedReason::Timeout));
    }

    #[tokio::test]
    async fn ekctl_failed() {
        let config = config(&[READ_ID], None);
        for body in [
            "echo 'not authorized' >&2\nexit 1",
            r#"echo '{"status":"error","error":"Calendar access denied"}'"#,
        ] {
            let fake = Fake::new(body);
            assert_eq!(
                check(&config, &fake).await,
                Health::Degraded(DegradedReason::EkctlFailed)
            );
        }
    }

    #[tokio::test]
    async fn calendar_missing() {
        let config = config(&[READ_ID, MISSING_ID], None);
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check(&config, &fake).await,
            Health::Degraded(DegradedReason::CalendarMissing)
        );
    }

    #[tokio::test]
    async fn missing_write_calendar_is_missing() {
        let config = config(&[READ_ID], Some(MISSING_ID));
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check(&config, &fake).await,
            Health::Degraded(DegradedReason::CalendarMissing)
        );
    }

    #[tokio::test]
    async fn missing_ekctl_binary_is_ekctl_failed() {
        let config = config(&[READ_ID], None);
        let dir = tempfile::tempdir().unwrap();
        let runner = Runner::new(dir.path().join("ekctl"), Duration::from_secs(5));
        let health = check_with(&config, &runner).await;
        assert_eq!(health, Health::Degraded(DegradedReason::EkctlFailed));
    }

    #[tokio::test]
    async fn reminder_list_counts_as_missing() {
        let config = config(&[READ_ID, "2F8BCC68-AD77-B8A4-9218-37BF6271D47D"], None);
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check(&config, &fake).await,
            Health::Degraded(DegradedReason::CalendarMissing)
        );
    }

    #[tokio::test]
    async fn no_lists_configured_never_runs_remindctl() {
        let config = config(&[READ_ID], None);
        let fake = reminders_fake(r#"{"authorized":false,"status":"denied"}"#);
        assert_eq!(
            check_reminders(&config, &fake).await,
            Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: KEYS,
            }
        );
        assert_eq!(fake.log(), "list\n");
    }

    #[tokio::test]
    async fn ok_counts_readable_lists() {
        let config = with_lists(&[READ_ID, ABSENT_LIST]);
        let fake = reminders_fake(r#"{"authorized":true,"status":"full-access"}"#);
        assert_eq!(
            check_reminders(&config, &fake).await,
            Health::Ok {
                calendars: 1,
                lists: Some(2),
                mail: None,
                auth: KEYS,
            }
        );
        assert_eq!(fake.log(), "list\nstatus\nlist\n");
    }

    #[tokio::test]
    async fn reminders_access_missing() {
        let config = with_lists(&[]);
        let fake = reminders_fake(r#"{"authorized":false,"status":"denied"}"#);
        assert_eq!(
            check_reminders(&config, &fake).await,
            Health::Degraded(DegradedReason::RemindersAccessMissing)
        );
        assert_eq!(fake.log(), "list\nstatus\n");
    }

    #[tokio::test]
    async fn remindctl_failures() {
        let config = with_lists(&[]);
        let calendars = Fake::printing("list_calendars.json");
        let calendars = calendars.runner();
        let failing = Fake::new("echo 'boom' >&2\nexit 1");
        let reminders = failing.remindctl_runner(StoreLock::default());
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars: &calendars,
                reminders: &reminders,
                policy: &Policy::new(&config),
                mail: None,
                auth: KEYS,
            })
            .await
            .health;
        assert_eq!(health, Health::Degraded(DegradedReason::RemindctlFailed));
        let slow = Fake::new("sleep 2");
        let reminders = remindctl::Runner::new(
            slow.program().to_path_buf(),
            Duration::from_millis(200),
            StoreLock::default(),
        );
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars: &calendars,
                reminders: &reminders,
                policy: &Policy::new(&config),
                mail: None,
                auth: KEYS,
            })
            .await
            .health;
        assert_eq!(health, Health::Degraded(DegradedReason::Timeout));
    }

    #[tokio::test]
    async fn result_is_cached() {
        let config = config(&[READ_ID], None);
        let fake = counting("0");
        let runner = fake.runner();
        let reminders = absent_remindctl(&runner);
        let policy = Policy::new(&config);
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE);
        for _ in 0..3 {
            let probe = Probe {
                calendars: &runner,
                reminders: &reminders,
                policy: &policy,
                mail: None,
                auth: KEYS,
            };
            assert_eq!(
                health.check(probe).await.health,
                Health::Ok {
                    calendars: 1,
                    lists: None,
                    mail: None,
                    auth: KEYS,
                }
            );
        }
        assert_eq!(fake.log(), "call\n");
    }

    fn failing_after_first(command: &str) -> Fake {
        Fake::new(&format!(
            "echo call >> \"$LOG\"\nif [ \"$(wc -l < \"$LOG\")\" -gt 1 ]; then {command}; fi\ncat '{}'",
            fixture("list_calendars.json").display()
        ))
    }

    async fn refreshed_twice(fake: &Fake, max_age: Duration) -> Report {
        let config = config(&[READ_ID], None);
        let runner = fake.runner_with_timeout(Duration::from_secs(1));
        let reminders = absent_remindctl(&runner);
        let policy = Policy::new(&config);
        let probe = Probe {
            calendars: &runner,
            reminders: &reminders,
            policy: &policy,
            mail: None,
            auth: KEYS,
        };
        let health = HealthCheck::new(&config, max_age);
        health.refresh(probe).await;
        health.refresh(probe).await;
        let report = health.check(probe).await;
        assert_eq!(fake.log(), "call\ncall\n");
        report
    }

    #[tokio::test]
    async fn one_timeout_keeps_the_passed_check_and_its_age() {
        let fake = failing_after_first("sleep 3");
        let Report {
            health,
            checked_age_s,
        } = refreshed_twice(&fake, HEALTH_MAX_AGE).await;
        assert_eq!(
            health,
            Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: KEYS,
            }
        );
        assert!(checked_age_s >= 1, "{checked_age_s}");
    }

    #[tokio::test]
    async fn timeouts_past_the_allowed_age_are_degraded() {
        let fake = failing_after_first("sleep 3");
        let report = refreshed_twice(&fake, Duration::from_millis(500)).await;
        assert_eq!(report.health, Health::Degraded(DegradedReason::Timeout));
    }

    #[tokio::test]
    async fn a_real_failure_replaces_the_passed_check_at_once() {
        let fake = failing_after_first("exit 1");
        let report = refreshed_twice(&fake, HEALTH_MAX_AGE).await;
        assert_eq!(report.health, Health::Degraded(DegradedReason::EkctlFailed));
    }

    #[tokio::test]
    async fn a_passed_check_replaces_a_first_timeout() {
        let config = config(&[READ_ID], None);
        let slow = counting("3");
        let slow = slow.runner_with_timeout(Duration::from_millis(200));
        let fast = Fake::printing("list_calendars.json");
        let fast = fast.runner();
        let reminders = absent_remindctl(&fast);
        let policy = Policy::new(&config);
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE);
        for (runner, passed) in [(&slow, false), (&fast, true)] {
            let probe = Probe {
                calendars: runner,
                reminders: &reminders,
                policy: &policy,
                mail: None,
                auth: KEYS,
            };
            health.refresh(probe).await;
            let health = health.check(probe).await.health;
            assert_eq!(matches!(health, Health::Ok { .. }), passed, "{health:?}");
        }
    }

    #[test]
    fn age_is_wall_clock_time() {
        let passed = Health::Ok {
            calendars: 1,
            lists: None,
            mail: None,
            auth: KEYS,
        };
        let failed = Health::Degraded(DegradedReason::EkctlFailed);
        let stale = Health::Degraded(DegradedReason::Timeout);
        for (ago, health, expected) in [
            (540, passed, passed),
            (660, passed, stale),
            (660, failed, failed),
            (-60, passed, passed),
        ] {
            let checked = Checked {
                at: Utc::now() - chrono::TimeDelta::seconds(ago),
                health,
            };
            assert_eq!(checked.report(HEALTH_MAX_AGE).health, expected, "{ago}");
        }
    }

    #[tokio::test]
    async fn mail_result_is_cached_with_the_rest() {
        let config = config(&[READ_ID], None);
        let fake = counting("0");
        let runner = fake.runner();
        let reminders = absent_remindctl(&runner);
        let policy = Policy::new(&config);
        let fixture = MailFixture::standard();
        let store = Arc::new(MailStore::new(fixture.config()));
        let probe = Probe {
            calendars: &runner,
            reminders: &reminders,
            policy: &policy,
            mail: Some(&store),
            auth: KEYS,
        };
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE);
        let Health::Ok {
            calendars: 1,
            lists: None,
            mail:
                Some(MailStatus {
                    accounts: 2,
                    newest_message_age_s: Some(_),
                }),
            auth: KEYS,
        } = health.check(probe).await.health
        else {
            panic!("mail status missing");
        };

        std::fs::write(
            fixture.root.join(MAIL_INDEX_RELATIVE_PATH),
            b"not a database at all, just text that is long enough to be read as a header",
        )
        .unwrap();
        let Health::Ok {
            calendars: 1,
            lists: None,
            mail: Some(_),
            auth: KEYS,
        } = health.check(probe).await.health
        else {
            panic!("cached result not reused");
        };
        assert_eq!(fake.log(), "call\n");

        health.refresh(probe).await;
        assert_eq!(
            health.check(probe).await.health,
            Health::Degraded(DegradedReason::MailNoAccess)
        );
        assert_eq!(fake.log(), "call\ncall\n");
    }

    #[tokio::test]
    async fn mail_is_not_checked_when_calendars_fail() {
        let config = config(&[READ_ID], None);
        let fake = Fake::new("exit 1");
        let runner = fake.runner();
        let reminders = absent_remindctl(&runner);
        let fixture = MailFixture::standard();
        let mut mail = fixture.config();
        mail.root = Some(fixture.root.join("missing"));
        let store = Arc::new(MailStore::new(mail));
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars: &runner,
                reminders: &reminders,
                policy: &Policy::new(&config),
                mail: Some(&store),
                auth: KEYS,
            })
            .await
            .health;
        assert_eq!(health, Health::Degraded(DegradedReason::EkctlFailed));
    }

    #[test]
    fn mail_problems_map_to_reasons() {
        assert_eq!(
            mail_reason(MailProblem::NoAccess),
            DegradedReason::MailNoAccess
        );
        assert_eq!(
            mail_reason(MailProblem::SchemaChanged),
            DegradedReason::MailSchemaChanged
        );
        assert_eq!(
            mail_reason(MailProblem::AccountMissing),
            DegradedReason::MailAccountMissing
        );
        for (reason, text) in [
            (DegradedReason::MailNoAccess, "mail no access"),
            (DegradedReason::MailSchemaChanged, "mail schema changed"),
            (DegradedReason::MailAccountMissing, "mail account missing"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), json!(text));
        }
    }

    #[tokio::test]
    async fn concurrent_checks_share_one_run() {
        let config = config(&[READ_ID], None);
        let fake = counting("0.3");
        let runner = Arc::new(fake.runner());
        let reminders = Arc::new(absent_remindctl(&runner));
        let policy = Arc::new(Policy::new(&config));
        let health = Arc::new(HealthCheck::new(&config, HEALTH_MAX_AGE));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let runner = Arc::clone(&runner);
            let reminders = Arc::clone(&reminders);
            let policy = Arc::clone(&policy);
            let health = Arc::clone(&health);
            tasks.push(tokio::spawn(async move {
                health
                    .check(Probe {
                        calendars: &runner,
                        reminders: &reminders,
                        policy: &policy,
                        mail: None,
                        auth: KEYS,
                    })
                    .await
                    .health
            }));
        }
        for task in tasks {
            assert_eq!(
                task.await.unwrap(),
                Health::Ok {
                    calendars: 1,
                    lists: None,
                    mail: None,
                    auth: KEYS,
                }
            );
        }
        assert_eq!(fake.log(), "call\n");
    }

    fn report(health: Health) -> Report {
        Report {
            health,
            checked_age_s: 7,
        }
    }

    async fn body(health: Health) -> serde_json::Value {
        let response = report(health).into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn response_bodies() {
        let response = report(Health::Degraded(DegradedReason::EkctlFailed)).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            serde_json::to_value(DegradedReason::CalendarMissing).unwrap(),
            json!("calendar missing")
        );
        assert_eq!(
            body(Health::Degraded(DegradedReason::RemindersAccessMissing)).await,
            json!({"status": "degraded", "reason": "reminders access missing"})
        );
        let ok = Health::Ok {
            calendars: 1,
            lists: None,
            mail: None,
            auth: KEYS,
        };
        assert_eq!(report(ok).into_response().status(), StatusCode::OK);
        assert_eq!(
            body(ok).await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "auth": {"jwks_keys": 1, "jwks_age_s": 0}})
        );
        assert_eq!(
            body(Health::Ok {
                calendars: 1,
                lists: Some(3),
                mail: None,
                auth: KEYS,
            })
            .await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "lists": 3, "auth": {"jwks_keys": 1, "jwks_age_s": 0}})
        );
        assert_eq!(
            body(Health::Ok {
                calendars: 1,
                lists: None,
                mail: Some(MailStatus {
                    accounts: 2,
                    newest_message_age_s: Some(42),
                }),
                auth: KEYS,
            })
            .await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "mail_accounts": 2, "newest_message_age_s": 42, "auth": {"jwks_keys": 1, "jwks_age_s": 0}})
        );
        assert_eq!(
            body(Health::Ok {
                calendars: 1,
                lists: None,
                mail: Some(MailStatus {
                    accounts: 1,
                    newest_message_age_s: None,
                }),
                auth: KEYS,
            })
            .await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "mail_accounts": 1, "newest_message_age_s": null, "auth": {"jwks_keys": 1, "jwks_age_s": 0}})
        );
    }

    fn auth(jwks_keys: usize, jwks_age_s: Option<u64>) -> AuthStatus {
        AuthStatus {
            jwks_keys,
            jwks_age_s,
        }
    }

    async fn check_auth(config: &Config, fake: &Fake, status: AuthStatus) -> Health {
        let runner = fake.runner();
        let reminders = absent_remindctl(&runner);
        HealthCheck::new(config, HEALTH_MAX_AGE)
            .check(Probe {
                calendars: &runner,
                reminders: &reminders,
                policy: &Policy::new(config),
                mail: None,
                auth: status,
            })
            .await
            .health
    }

    #[tokio::test]
    async fn loaded_auth_keys_are_reported() {
        let config = config(&[READ_ID], None);
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check_auth(&config, &fake, auth(2, Some(60))).await,
            Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: auth(2, Some(60)),
            }
        );
    }

    #[tokio::test]
    async fn no_auth_keys_is_degraded() {
        let config = config(&[READ_ID], None);
        let fake = Fake::printing("list_calendars.json");
        assert_eq!(
            check_auth(&config, &fake, auth(0, None)).await,
            Health::Degraded(DegradedReason::AuthJwksUnavailable)
        );
    }

    #[tokio::test]
    async fn failing_calendars_win_over_missing_auth_keys() {
        let config = config(&[READ_ID], None);
        let fake = Fake::new("exit 1");
        assert_eq!(
            check_auth(&config, &fake, auth(0, None)).await,
            Health::Degraded(DegradedReason::EkctlFailed)
        );
    }

    #[tokio::test]
    async fn auth_keys_are_read_on_every_check_past_the_cache() {
        let config = config(&[READ_ID], None);
        let fake = counting("0");
        let runner = fake.runner();
        let reminders = absent_remindctl(&runner);
        let policy = Policy::new(&config);
        let health = HealthCheck::new(&config, HEALTH_MAX_AGE);
        let probe = |status| Probe {
            calendars: &runner,
            reminders: &reminders,
            policy: &policy,
            mail: None,
            auth: status,
        };

        let first = health.check(probe(auth(0, None))).await.health;
        let second = health.check(probe(auth(1, Some(0)))).await.health;

        assert_eq!(first, Health::Degraded(DegradedReason::AuthJwksUnavailable));
        assert_eq!(
            second,
            Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: auth(1, Some(0)),
            }
        );
        assert_eq!(fake.log(), "call\n");
    }

    #[tokio::test]
    async fn auth_response_bodies() {
        assert_eq!(
            serde_json::to_value(DegradedReason::AuthJwksUnavailable).unwrap(),
            json!("auth jwks unavailable")
        );
        assert_eq!(
            body(Health::Degraded(DegradedReason::AuthJwksUnavailable)).await,
            json!({"status": "degraded", "reason": "auth jwks unavailable"})
        );
        assert_eq!(
            body(Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: auth(2, Some(3600)),
            })
            .await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "auth": {"jwks_keys": 2, "jwks_age_s": 3600}})
        );
        assert_eq!(
            body(Health::Ok {
                calendars: 1,
                lists: None,
                mail: None,
                auth: auth(1, None),
            })
            .await,
            json!({"status": "ok", "version": env!("CARGO_PKG_VERSION"), "checked_age_s": 7, "calendars": 1, "auth": {"jwks_keys": 1, "jwks_age_s": null}})
        );
    }
}
