use std::path::PathBuf;
use std::time::Duration;

use clap::builder::BoolishValueParser;
use clap::{Args, Parser, Subcommand};

/// Every setting also reads from its environment variable; a `.env` in the
/// working directory is loaded first.
#[derive(Parser)]
#[command(
    name = "mdviewer",
    version,
    about = "Markdown/text viewer with full-text search over documents stored in S3"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Run the web server with the UI (reads the search index)
    Server(ServerArgs),
    /// Run the background job runner: periodic sync plus the reindex and
    /// sync requests the UI queues in the database
    JobRunner(JobRunnerArgs),
    /// Prompt for a password and print the AUTH_CREDENTIAL_B64 value for it
    GenAuth(GenAuthArgs),
}

#[derive(Args)]
pub struct ServerArgs {
    /// Address to bind: HOST:PORT, :PORT (every interface, IPv4 and IPv6) or
    /// [IPV6]:PORT
    #[arg(long, env = "BIND", default_value = ":3000", value_parser = parse_bind)]
    pub bind: Bind,

    /// Turn authentication off entirely; the variable must be a clear
    /// true/false (y, yes, t, true, on, 1 / n, no, f, false, off, 0), so a typo fails
    /// start-up instead of turning authentication off
    #[arg(long, env = "AUTH_DISABLED", value_parser = BoolishValueParser::new())]
    pub auth_disabled: bool,

    /// base64("username:bcryptHash"), as `mdviewer gen-auth` prints it;
    /// required unless authentication is disabled
    #[arg(
        long,
        env = "AUTH_CREDENTIAL_B64",
        hide_env_values = true,
        required_unless_present = "auth_disabled"
    )]
    pub auth_credential_b64: Option<String>,

    #[command(flatten)]
    pub db: DbArgs,
}

#[derive(Args)]
pub struct JobRunnerArgs {
    /// How often to check the timestamp manifest for updated entries (e.g.
    /// 15m, 1h, 90s), or `off` to only run what the UI requests
    #[arg(long, env = "SYNC_EVERY", default_value = "15m", value_parser = parse_sync_every)]
    pub sync_every: SyncEvery,

    /// Only index keys under this prefix; the timestamp manifest is read from
    /// `{prefix}/timestamp_v1.json`
    #[arg(long, env = "S3_INDEX_PREFIX", default_value = "")]
    pub s3_index_prefix: String,

    #[command(flatten)]
    pub s3: S3Args,

    #[command(flatten)]
    pub db: DbArgs,
}

#[derive(Args)]
pub struct GenAuthArgs {
    /// Login username (must not contain ':')
    pub username: String,
}

#[derive(Args)]
pub struct S3Args {
    /// S3-compatible endpoint URL (https:// is assumed without a scheme)
    #[arg(long, env = "S3_ENDPOINT")]
    pub s3_endpoint: String,

    /// Bucket holding the documents
    #[arg(long, env = "S3_BUCKET")]
    pub s3_bucket: String,

    #[arg(long, env = "S3_REGION", default_value = "us-east-1")]
    pub s3_region: String,

    #[arg(long, env = "S3_ACCESS_KEY_ID", hide_env_values = true)]
    pub s3_access_key_id: String,

    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true)]
    pub s3_secret_access_key: String,
}

#[derive(Args)]
pub struct DbArgs {
    /// SQLite search index, shared by `server` and `job-runner`
    #[arg(
        long = "db",
        env = "SQLITE_DB_PATH",
        default_value = "./data/search.sqlite"
    )]
    pub path: PathBuf,
}

/// The periodic sync interval; `None` turns the periodic check off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SyncEvery(pub Option<Duration>);

fn parse_sync_every(s: &str) -> Result<SyncEvery, String> {
    if s.trim().eq_ignore_ascii_case("off") {
        return Ok(SyncEvery(None));
    }
    parse_duration(s).map(|d| SyncEvery(Some(d)))
}

/// `1h30m`, `15m`, `90s`: whole numbers with an `h`, `m` or `s` unit each.
fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("duration must not be empty".into());
    }
    let mut total_secs: u64 = 0;
    let mut current = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            current.push(c);
            continue;
        }
        let n: u64 = current
            .parse()
            .map_err(|_| format!("invalid number in duration: {s}"))?;
        current.clear();
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(format!("unknown duration unit '{c}', use h/m/s")),
        };
        total_secs = n
            .checked_mul(unit)
            .and_then(|secs| total_secs.checked_add(secs))
            .ok_or_else(|| format!("duration too large: {s}"))?;
    }
    if !current.is_empty() {
        return Err(format!("missing unit suffix in duration: {s} (use h/m/s)"));
    }
    if total_secs == 0 {
        return Err("duration must be greater than zero".into());
    }
    Ok(Duration::from_secs(total_secs))
}

/// Where the server listens.
#[derive(Clone, Debug, PartialEq)]
pub enum Bind {
    /// `:PORT`: every interface, IPv4 and IPv6.
    AnyInterface(u16),
    /// `HOST:PORT` or `[IPV6]:PORT`, as `TcpListener::bind` takes it.
    Addr(String),
}

/// `HOST:PORT`, `:PORT` or `[IPV6]:PORT`.
fn parse_bind(s: &str) -> Result<Bind, String> {
    let s = s.trim();
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (host, port) = rest
            .split_once("]:")
            .ok_or_else(|| format!("invalid bind address \"{s}\": expected [IPV6]:PORT"))?;
        (format!("[{host}]"), port)
    } else {
        let (host, port) = s
            .rsplit_once(':')
            .ok_or_else(|| format!("invalid bind address \"{s}\": expected HOST:PORT or :PORT"))?;
        if host.contains(':') {
            return Err(format!(
                "invalid bind address \"{s}\": IPv6 must use brackets, e.g. [::1]:3000"
            ));
        }
        (host.to_string(), port)
    };
    let port: u16 = port
        .parse()
        .map_err(|_| format!("invalid bind address \"{s}\": bad port"))?;
    Ok(if host.is_empty() {
        Bind::AnyInterface(port)
    } else {
        Bind::Addr(format!("{host}:{port}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bind_forms() {
        let addr = |a: &str| Bind::Addr(a.to_string());
        assert_eq!(parse_bind(":3000").unwrap(), Bind::AnyInterface(3000));
        assert_eq!(
            parse_bind("127.0.0.1:8080").unwrap(),
            addr("127.0.0.1:8080")
        );
        assert_eq!(parse_bind("localhost:0").unwrap(), addr("localhost:0"));
        assert_eq!(parse_bind("[::1]:3000").unwrap(), addr("[::1]:3000"));
        assert_eq!(parse_bind("[::]:3000").unwrap(), addr("[::]:3000"));
        for bad in ["3000", "::1:3000", "host:abc", "[::1]", ":99999"] {
            assert!(parse_bind(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sync_every_forms() {
        assert_eq!(
            parse_sync_every("15m").unwrap(),
            SyncEvery(Some(Duration::from_secs(900)))
        );
        assert_eq!(
            parse_sync_every("1h30s").unwrap(),
            SyncEvery(Some(Duration::from_secs(3630)))
        );
        assert_eq!(parse_sync_every("OFF").unwrap(), SyncEvery(None));
        for bad in ["", "0s", "15", "5d", "m"] {
            assert!(parse_sync_every(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn auth_credential_is_required_unless_disabled() {
        assert!(Cli::try_parse_from(["mdviewer", "server"]).is_err());
        assert!(Cli::try_parse_from(["mdviewer", "server", "--auth-disabled"]).is_ok());
        let cli =
            Cli::try_parse_from(["mdviewer", "server", "--auth-credential-b64", "x"]).unwrap();
        let Commands::Server(args) = cli.command else {
            panic!("expected server");
        };
        assert!(!args.auth_disabled);
        assert_eq!(args.bind, Bind::AnyInterface(3000));
    }
}
