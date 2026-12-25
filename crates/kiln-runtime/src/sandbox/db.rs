//! The sandboxes' shared Postgres (`kiln-postgres`): a role per work item, a database per sandbox.
//!
//! Each work item gets a role (`kiln_wi_<slug>_<hash>`) whose password is derived from Kiln's database secret, so it is
//! never stored. Each sandbox that asks for one gets a fresh database (`kiln_db_<slug>_<hash>`) owned by that role, which
//! no other role may connect to. Ownership keeps work items apart: a role cannot read another's objects, and cannot make
//! roles. When the work item is done, every database its role owns (the sandboxes' and those `#[sqlx::test]` made) is
//! dropped, then the role.
//!
//! The administrator's SQL runs as `postgres` inside the container (`docker exec -i -u postgres kiln-postgres psql`), with
//! the SQL on standard input, never in the argument vector. Every name is checked against `^[a-z0-9_]+$` before it reaches
//! any SQL, and is quoted anyway.

use std::fmt;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use super::docker::daemon_says;
use super::docker_net::POSTGRES_CONTAINER;
use super::{CommandRunner, ExecOutput, SandboxError};
use crate::config::SandboxConfig;
use crate::shared::source::SecretString;

/// The port the sandboxes reach Postgres on.
pub(crate) const POSTGRES_PORT: u16 = 5432;
/// The prefix of every work item's role; the sweep touches no other role.
const ROLE_PREFIX: &str = "kiln_wi_";
/// The prefix of every sandbox's database.
const DATABASE_PREFIX: &str = "kiln_db_";
/// The prefix of the databases `#[sqlx::test]` makes; dropped only when a work item's role owns them.
const SQLX_TEST_PREFIX: &str = "_sqlx_test_";
/// The longest name Postgres keeps whole.
const MAX_NAME: usize = 63;
/// The longest slug in a role's or a database's name.
const MAX_SLUG: usize = 30;
/// The hex digits of the SHA-256 that end each name, so that names that slug alike never share a role or a database.
const HASH_DIGITS: usize = 10;
/// How long one `psql` call may take.
const PSQL_TIMEOUT: Duration = Duration::from_secs(60);
/// What `psql` says (with `VERBOSITY=verbose`) when the database to create is already there.
const DUPLICATE_DATABASE: &str = "ERROR:  42P04:";
/// The databases a work item's role owns that Kiln drops with it, as a Postgres pattern; `droppable` checks again.
const DROPPABLE_PATTERN: &str = "^(kiln_db_[a-z0-9_]+|_sqlx_test_[A-Za-z0-9_]+)$";
/// The roles the sweep may drop, as a Postgres pattern; checked again here.
const ROLE_PATTERN: &str = "^kiln_wi_[a-z0-9_]+$";
/// The most connections a role may be given.
const MAX_CONNECTIONS: u32 = 1000;
/// The longest statement timeout a role may be given: a day.
const MAX_STATEMENT_SECS: u32 = 86_400;
/// What the superuser's password is derived from.
const SUPERUSER_LABEL: &[u8] = b"kiln postgres superuser\0";
/// The PBKDF2 iterations of a role's SCRAM-SHA-256 verifier: Postgres's own default.
const SCRAM_ITERATIONS: u32 = 4096;

/// What each work item's role may use, bounded so that Postgres always takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DbLimits {
    /// The connections the role may hold at once.
    connection_limit: u32,
    /// How long one of the role's statements may run, in seconds.
    statement_timeout_secs: u32,
}

impl DbLimits {
    /// 1 to 1000 connections, and a statement timeout of 1 second to a day; anything else is refused.
    pub fn new(connection_limit: u32, statement_timeout_secs: u32) -> Result<DbLimits, String> {
        if !(1..=MAX_CONNECTIONS).contains(&connection_limit) {
            return Err(format!("db_connection_limit must be 1 to {MAX_CONNECTIONS}, not {connection_limit}"));
        }
        if !(1..=MAX_STATEMENT_SECS).contains(&statement_timeout_secs) {
            return Err(format!("db_statement_timeout_secs must be 1 to {MAX_STATEMENT_SECS}, not {statement_timeout_secs}"));
        }
        Ok(DbLimits { connection_limit, statement_timeout_secs })
    }
}

impl TryFrom<&SandboxConfig> for DbLimits {
    type Error = String;
    fn try_from(cfg: &SandboxConfig) -> Result<DbLimits, String> {
        DbLimits::new(cfg.db_connection_limit, cfg.db_statement_timeout_secs)
    }
}

/// The work items Kiln still has, for the sweep. Only a lookup that succeeded may build one: an empty list from a
/// lookup that failed would have every role dropped.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct LiveWorkItems(Vec<String>);

impl LiveWorkItems {
    /// The work items a successful lookup found. Never build one from a lookup that failed or was not made.
    pub fn from_lookup(work_items: Vec<String>) -> LiveWorkItems {
        LiveWorkItems(work_items)
    }
}

/// A sandbox's `DATABASE_URL`. Its `Debug` hides the password.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DatabaseUrl(String);

impl DatabaseUrl {
    /// The URL, for the one place that hands it to the sandbox.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `scheme://user:password@rest`: everything between the user's `:` and the `@` is the password.
        let shown = match self.0.split_once("://").and_then(|(scheme, rest)| Some((scheme, rest.split_once('@')?))) {
            Some((scheme, (credentials, host))) => {
                let user = credentials.split_once(':').map_or(credentials, |(user, _)| user);
                format!("{scheme}://{user}:<redacted>@{host}")
            }
            None => "<redacted>".to_string(),
        };
        f.debug_tuple("DatabaseUrl").field(&shown).finish()
    }
}

/// Drops a work item's databases and role; what removing a worktree calls.
pub(crate) trait WorkItemDatabases {
    fn drop_work_item(&self, work_item: &str) -> Result<(), String>;
}

/// The administrator of the shared Postgres.
pub(crate) struct Db<R: CommandRunner> {
    runner: R,
    secret: SecretString,
    limits: DbLimits,
    /// The Postgres container: `kiln-postgres`, another only in the live tests.
    container: String,
}

impl<R: CommandRunner> Db<R> {
    pub fn new(runner: R, secret: SecretString, limits: DbLimits) -> Db<R> {
        Db { runner, secret, limits, container: POSTGRES_CONTAINER.to_string() }
    }

    /// The administrator `[sandbox]` describes: its limits, and the secret read from `db_secret_file` (0600 or 0400).
    pub fn from_config(runner: R, cfg: &SandboxConfig) -> Result<Db<R>, String> {
        let limits = DbLimits::try_from(cfg)?;
        let secret = SecretString::from_owner_only_file(&cfg.db_secret_file)?;
        Ok(Db::new(runner, secret, limits))
    }

    /// The same administrator, of another Postgres container (the infrastructure's live test names its own).
    pub fn in_container(mut self, container: &str) -> Db<R> {
        self.container = container.to_string();
        self
    }

    /// Makes the work item's role, or brings one already there back to what it should be: its password, `LOGIN CREATEDB`,
    /// no other powers, the connection limit, and no setting but the statement timeout: a role may change its own settings
    /// (`ALTER ROLE self SET`), and those of one gate's code must not reach the item's next gate. (A setting it made for one
    /// database holds in that database alone, and is dropped with it.) Safe to call from two processes at once. Postgres gets
    /// only the password's SCRAM-SHA-256 verifier, never the password.
    pub fn ensure_role(&self, work_item: &str) -> Result<(), String> {
        let role = role_name(work_item)?;
        let verifier = scram_verifier(&self.secret, work_item);
        let DbLimits { connection_limit, statement_timeout_secs } = self.limits;
        let (ident, literal) = (quote_ident(&role)?, quote_literal(&role));
        // One transaction, behind a lock per role, so two creators never race on the same catalog row; a role that is
        // already there (made by another process) is not an error.
        let sql = format!(
            "BEGIN;\n\
             SELECT pg_advisory_xact_lock(hashtext({literal}));\n\
             DO $kiln$ BEGIN\n  CREATE ROLE {ident};\nEXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;\nEND $kiln$;\n\
             ALTER ROLE {ident} WITH LOGIN CREATEDB NOSUPERUSER NOCREATEROLE NOREPLICATION NOBYPASSRLS CONNECTION LIMIT {connection_limit} PASSWORD {};\n\
             ALTER ROLE {ident} RESET ALL;\n\
             ALTER ROLE {ident} SET statement_timeout = '{statement_timeout_secs}s';\n\
             COMMIT;\n",
            quote_literal(&verifier)
        );
        self.psql(&sql, &[&verifier]).map(drop)
    }

    /// Makes the sandbox's database, owned by the work item's role (which `ensure_role` made), that no other role may
    /// connect to (it takes no connection at all until PUBLIC has lost the right), and gives its URL. A database of that name the role already owns (a retried create) is fine; one
    /// another role owns is an error.
    pub fn create_database(&self, work_item: &str, sandbox: &str) -> Result<DatabaseUrl, String> {
        let role = role_name(work_item)?;
        let database = database_name(sandbox)?;
        let password = role_password(&self.secret, work_item);
        let (db_ident, role_ident) = (quote_ident(&database)?, quote_ident(&role)?);
        let open = format!("REVOKE ALL ON DATABASE {db_ident} FROM PUBLIC;\nALTER DATABASE {db_ident} ALLOW_CONNECTIONS true;\n");
        let create = format!("CREATE DATABASE {db_ident} OWNER {role_ident} ALLOW_CONNECTIONS false;\n{open}");
        match self.run_psql(&create) {
            Ok(output) if output.status == 0 => {}
            Ok(output) if output.stderr.contains(DUPLICATE_DATABASE) => {
                let owner = self.psql(&format!("SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = {};\n", quote_literal(&database)), &[])?;
                if owner.trim() != role {
                    return Err(format!("the database {database} is already there and {role} does not own it"));
                }
                self.psql(&open, &[])?;
            }
            other => return Err(self.describe(other, &[])),
        }
        Ok(DatabaseUrl(format!("postgres://{role}:{password}@{}:{POSTGRES_PORT}/{database}", self.container)))
    }

    /// Drops the sandbox's database, ending any connection to it, and the `#[sqlx::test]` databases its role owns that
    /// nothing is connected to. A database that is not there is not an error.
    ///
    /// sqlx names a test's database after the test alone, and drops it before the test runs again: one left behind under
    /// one work item's role would fail that test for every other work item, which may not drop it. They are not forced, as
    /// another sandbox of the same work item may be using one.
    pub fn drop_database(&self, sandbox: &str) -> Result<(), String> {
        let database = database_name(sandbox)?;
        // The owner is read before the sandbox's database goes. Names are the role's to choose: hex, as in `drop_role`.
        let listing = self.psql(
            &format!(
                "SELECT d.datname ~ '{DROPPABLE_PATTERN}', encode(convert_to(d.datname, 'UTF8'), 'hex') FROM pg_database d \
                 WHERE d.datdba = (SELECT datdba FROM pg_database WHERE datname = {}) AND starts_with(d.datname, '{SQLX_TEST_PREFIX}') \
                 AND NOT EXISTS (SELECT 1 FROM pg_stat_activity a WHERE a.datname = d.datname) ORDER BY 2;\n",
                quote_literal(&database)
            ),
            &[],
        );
        // The sandbox's own database goes whatever the listing said: the role's code can make it fail.
        let mut outcome = self.psql(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE);\n", quote_ident(&database)?), &[]).map(drop);
        let listing = match listing {
            Ok(listing) => listing,
            Err(e) => return outcome.and(Err(e)),
        };
        for line in listing.lines() {
            if let Some(("t", name)) = line.split_once('|')
                && let Some(name) = unhex(name).filter(|n| droppable(n) && n.starts_with(SQLX_TEST_PREFIX))
            {
                let dropped = self.psql(&format!("DROP DATABASE IF EXISTS {};\n", quote_ident(&name)?), &[]).map(drop);
                outcome = outcome.and(dropped);
            }
        }
        outcome
    }

    /// Drops every database the work item's role owns (its sandboxes' and those `#[sqlx::test]` made), then the role.
    /// A role that is not there is not an error.
    pub fn drop_work_item(&self, work_item: &str) -> Result<(), String> {
        self.drop_role(&role_name(work_item)?).map(drop)
    }

    /// Drops every `kiln_wi_` role whose work item is not live, with its databases; gives the names of the databases and
    /// roles it dropped. No other role is touched. `live` looks the live work items up; it is called after the roles are
    /// listed, so a role made for a new work item in between is not in the listing rather than taken for stale. A lookup
    /// that fails, or a live work item that names no role, is an error, and then nothing is dropped.
    pub fn sweep(&self, live: impl FnOnce() -> Result<LiveWorkItems, String>) -> Result<Vec<String>, String> {
        let listing =
            self.psql(&format!("SELECT encode(convert_to(rolname, 'UTF8'), 'hex') FROM pg_roles WHERE rolname ~ '{ROLE_PATTERN}' ORDER BY 1;\n"), &[])?;
        let live = live()?.0.iter().map(|w| role_name(w)).collect::<Result<Vec<_>, _>>()?;
        let listed: Vec<String> = listing.lines().filter_map(unhex).collect();
        let mut dropped = Vec::new();
        let mut errors = Vec::new();
        for role in listed.iter().filter(|r| r.starts_with(ROLE_PREFIX) && check_name(r).is_ok() && !live.contains(r)) {
            match self.drop_role(role) {
                Ok(databases) => {
                    dropped.extend(databases);
                    dropped.push(role.to_string());
                }
                Err(e) => errors.push(e),
            }
        }
        if errors.is_empty() { Ok(dropped) } else { Err(format!("the sweep dropped {dropped:?} but not everything: {}", errors.join("; "))) }
    }

    /// Stops the role logging in and ends its sessions, drops every database it owns, then drops it; gives the databases
    /// it dropped. A database of a name Kiln does not make is left, and the role with it, and that is an error.
    ///
    /// The role runs untrusted code and may name its databases anything, a newline included, so the listing gives each
    /// name in hex, one to a line, with whether it matched `DROPPABLE_PATTERN`; the name is checked again here.
    fn drop_role(&self, role: &str) -> Result<Vec<String>, String> {
        let (ident, literal) = (quote_ident(role)?, quote_literal(role));
        let listing = self.psql(
            &format!(
                "DO $kiln$ BEGIN\n  ALTER ROLE {ident} NOLOGIN;\n  PERFORM pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = {literal};\n\
                 EXCEPTION WHEN undefined_object THEN NULL;\nEND $kiln$;\n\
                 SELECT d.datname ~ '{DROPPABLE_PATTERN}', encode(convert_to(d.datname, 'UTF8'), 'hex') \
                 FROM pg_database d JOIN pg_roles r ON r.oid = d.datdba WHERE r.rolname = {literal} ORDER BY 2;\n"
            ),
            &[],
        )?;
        let mut ours = Vec::new();
        let mut foreign = Vec::new();
        for line in listing.lines().filter(|l| !l.is_empty()) {
            match line.split_once('|').and_then(|(matched, name)| Some((matched == "t", unhex(name)?))) {
                Some((true, name)) if droppable(&name) => ours.push(name),
                Some((_, name)) => foreign.push(name),
                None => foreign.push(format!("<an unreadable listing line {line:?}>")),
            }
        }
        let mut sql = String::new();
        for name in &ours {
            sql.push_str(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE);\n", quote_ident(name)?));
        }
        if foreign.is_empty() {
            sql.push_str(&format!("DROP ROLE IF EXISTS {ident};\n"));
        }
        if !sql.is_empty() {
            self.psql(&sql, &[])?;
        }
        if !foreign.is_empty() {
            // Kiln never makes these: the work item's own code did, perhaps to have Kiln drop another's database.
            eprintln!("kiln: SECURITY: the role {role} owns databases Kiln did not make; they and the role are kept for a person to look at: {foreign:?}");
            return Err(format!("{role} still owns databases Kiln does not drop: {foreign:?}; the role is kept"));
        }
        Ok(ours)
    }

    /// Runs the SQL as `postgres`; gives its output (`-At`: unaligned, no headers) or an error. The error never holds the
    /// SQL, nor any of `hide`.
    fn psql(&self, sql: &str, hide: &[&str]) -> Result<String, String> {
        match self.run_psql(sql) {
            Ok(output) if output.status == 0 => Ok(output.stdout),
            other => Err(self.describe(other, hide)),
        }
    }

    fn run_psql(&self, sql: &str) -> Result<ExecOutput, SandboxError> {
        let args: Vec<String> =
            ["exec", "-i", "-u", "postgres", &self.container, "psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose", "-d", "postgres"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        self.runner.run("docker", &args, Some(sql), PSQL_TIMEOUT)
    }

    /// What a failed `psql` call says: never the SQL (psql's `LINE n:` quotes it), never the role's password.
    fn describe(&self, result: Result<ExecOutput, SandboxError>, hide: &[&str]) -> String {
        let container = &self.container;
        let output = match result {
            Ok(output) => output,
            Err(SandboxError::TimedOut) => return format!("psql in {container} timed out after {}s", PSQL_TIMEOUT.as_secs()),
            Err(SandboxError::Failed(why)) => return format!("psql in {container} cannot be run: {why}"),
            Err(other) => return format!("psql in {container} failed: {other:?}"),
        };
        if daemon_says(&output, &["No such container", "is not running"]) {
            return format!("the Postgres container {container} is not running");
        }
        let said: Vec<&str> = output
            .stderr
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("ERROR:") || l.contains("FATAL:") || l.starts_with("Error response from daemon:"))
            .collect();
        let mut text = format!("psql in {container} exited {}", output.status);
        if !said.is_empty() {
            text.push_str(": ");
            text.push_str(&said.join(" "));
        }
        for secret in hide.iter().copied().chain([self.secret.expose()]).filter(|s| !s.is_empty()) {
            text = text.replace(secret, "<redacted>");
        }
        text
    }
}

impl<R: CommandRunner> WorkItemDatabases for Db<R> {
    fn drop_work_item(&self, work_item: &str) -> Result<(), String> {
        Db::drop_work_item(self, work_item)
    }
}

/// The work item's role: `kiln_wi_<slug>_<first 10 hex digits of the work item's SHA-256>`.
pub(crate) fn role_name(work_item: &str) -> Result<String, String> {
    hashed_name(ROLE_PREFIX, "work item", work_item)
}

/// The sandbox's database: `kiln_db_<slug>_<first 10 hex digits of the sandbox name's SHA-256>`.
pub(crate) fn database_name(sandbox: &str) -> Result<String, String> {
    hashed_name(DATABASE_PREFIX, "sandbox", sandbox)
}

/// The role's password: the hex HMAC-SHA256 of the work item under Kiln's database secret.
pub(crate) fn role_password(secret: &SecretString, work_item: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.expose().as_bytes()).expect("HMAC takes a key of any length");
    mac.update(work_item.as_bytes());
    hex(&mac.finalize().into_bytes())
}

/// The password of the Postgres superuser: the hex HMAC-SHA256 of a fixed label under Kiln's database secret. The label
/// holds a NUL, which no work item does, so it is never a work item's role password. Kiln itself never uses it (its SQL
/// runs through `docker exec`); it only has to be one nobody else knows.
pub(crate) fn superuser_password(secret: &SecretString) -> String {
    hex(&hmac_sha256(secret.expose().as_bytes(), SUPERUSER_LABEL))
}

/// The verifier Postgres stores for the role's password (`SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`,
/// RFC 5802 and RFC 7677), so that the password itself never reaches Postgres or its logs. The salt is derived from the
/// secret and the work item, so the verifier is the same every time `ensure_role` runs. The password is hex, which
/// SASLprep leaves as it is.
pub(crate) fn scram_verifier(secret: &SecretString, work_item: &str) -> String {
    let password = role_password(secret, work_item);
    let salt = &hmac_sha256(secret.expose().as_bytes(), &[b"scram-sha-256 salt\0".as_slice(), work_item.as_bytes()].concat())[..16];
    // SCRAM's Hi(): PBKDF2-HMAC-SHA256 of one 32-byte block (RFC 8018 section 5.2).
    let keyed = Hmac::<Sha256>::new_from_slice(password.as_bytes()).expect("HMAC takes a key of any length");
    let mut block = keyed.clone().chain_update(salt).chain_update(1u32.to_be_bytes()).finalize().into_bytes();
    let mut salted: [u8; 32] = block.into();
    for _ in 1..SCRAM_ITERATIONS {
        block = keyed.clone().chain_update(block).finalize().into_bytes();
        salted.iter_mut().zip(block.iter()).for_each(|(s, b)| *s ^= b);
    }
    let stored_key = Sha256::digest(hmac_sha256(&salted, b"Client Key"));
    let server_key = hmac_sha256(&salted, b"Server Key");
    format!("SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}", base64(salt), base64(&stored_key), base64(&server_key))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length").chain_update(message).finalize().into_bytes().into()
}

/// Standard base64, padded (RFC 4648 section 4).
pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            text.push(if i <= chunk.len() { char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]) } else { '=' });
        }
    }
    text
}

/// `<prefix><slug>_<hash>`. The slug is the text lowercased, each run of characters outside `[a-z0-9]` one `_`, no `_`
/// at either end, at most 30 characters; it may be empty, as the hash still tells names apart. The text may not.
fn hashed_name(prefix: &str, what: &str, text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err(format!("an empty {what} names no database object"));
    }
    let mut slug = String::new();
    for c in text.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('_') {
            slug.push('_');
        }
    }
    slug.truncate(MAX_SLUG);
    let slug = slug.trim_end_matches('_');
    let name = format!("{prefix}{slug}_{}", &hex(&Sha256::digest(text.as_bytes()))[..HASH_DIGITS]);
    check_name(&name)?;
    Ok(name)
}

/// A name Kiln puts in SQL: 1 to 63 of `[a-z0-9_]`.
fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(format!("not a safe database name: {name:?}"));
    }
    Ok(())
}

/// A database a work item's role owns that Kiln drops with it: a sandbox's, or one `#[sqlx::test]` made.
fn droppable(name: &str) -> bool {
    // sqlx's own names are base64 in both cases; Kiln's are lowercase.
    match name.strip_prefix(SQLX_TEST_PREFIX) {
        Some(rest) => !rest.is_empty() && name.len() <= MAX_NAME && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        None => name.starts_with(DATABASE_PREFIX) && check_name(name).is_ok(),
    }
}

/// The name as an SQL identifier, checked first.
fn quote_ident(name: &str) -> Result<String, String> {
    if !droppable(name) {
        check_name(name)?;
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}

/// The text as an SQL string literal.
fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Lowercase hex, two digits a byte.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The UTF-8 text a line of lowercase or uppercase hex digits spells, or `None`.
fn unhex(text: &str) -> Option<String> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    const SECRET: &str = "made-up-db-secret";
    /// HMAC-SHA256("made-up-db-secret", "WI-12"), worked out apart from this code (`openssl dgst -sha256 -hmac`).
    const WI_12_PASSWORD: &str = "c45ef0420564ba90811faf5a23544f94504f9ea80d05e5e0323218017027a519";
    const ROLE_12: &str = "kiln_wi_wi_12_8fc29590e2";
    /// The SCRAM-SHA-256 verifier of WI_12_PASSWORD (salt HMAC-SHA256(secret, "scram-sha-256 salt\0WI-12")[..16], 4096
    /// iterations), worked out apart from this code with Python's `hashlib.pbkdf2_hmac`.
    const WI_12_VERIFIER: &str =
        "SCRAM-SHA-256$4096:MRkCfyvN+66ldLZMXXwF2Q==$e1lQ4saTRDhG33oRS0XAOT0sLAlHPMiQglbsqrxf9eo=:6hK+8O40CXVgSkt4TtxYrnef3KMxc2x4xCc4PoK+ecY=";

    /// One call: the program, its argument vector and its stdin.
    type Call = (String, Vec<String>, Option<String>);

    /// Records each call and answers from a queue.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<Call>>,
        answers: RefCell<VecDeque<Result<ExecOutput, SandboxError>>>,
    }

    impl Fake {
        fn answering(answers: Vec<Result<ExecOutput, SandboxError>>) -> Fake {
            Fake { calls: RefCell::default(), answers: RefCell::new(answers.into()) }
        }
        fn stdin(&self, call: usize) -> String {
            self.calls.borrow()[call].2.clone().expect("SQL on stdin")
        }
        fn count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    impl CommandRunner for &Fake {
        fn run(&self, program: &str, args: &[String], stdin: Option<&str>, timeout: Duration) -> Result<ExecOutput, SandboxError> {
            assert_eq!(timeout, PSQL_TIMEOUT);
            self.calls.borrow_mut().push((program.to_string(), args.to_vec(), stdin.map(str::to_string)));
            self.answers.borrow_mut().pop_front().expect("an unexpected extra call")
        }
    }

    fn db(fake: &Fake) -> Db<&Fake> {
        Db::new(fake, SecretString::new(SECRET.into()), DbLimits::new(20, 600).unwrap())
    }

    /// A database listing as `drop_role` asks for it: whether the server's pattern matched, then the name in hex.
    fn owned(names: &[&str]) -> String {
        names.iter().map(|n| format!("{}|{}\n", if droppable(n) { "t" } else { "f" }, hex(n.as_bytes()))).collect()
    }

    /// A role listing as `sweep` asks for it: each name in hex.
    fn roles(names: &[&str]) -> String {
        names.iter().map(|n| format!("{}\n", hex(n.as_bytes()))).collect()
    }

    fn live(items: &[&str]) -> impl FnOnce() -> Result<LiveWorkItems, String> {
        let items: Vec<String> = items.iter().map(|s| s.to_string()).collect();
        move || Ok(LiveWorkItems::from_lookup(items))
    }

    fn out(status: i32, stdout: &str, stderr: &str) -> Result<ExecOutput, SandboxError> {
        Ok(ExecOutput { status, stdout: stdout.into(), stderr: stderr.into() })
    }

    fn ok(stdout: &str) -> Result<ExecOutput, SandboxError> {
        out(0, stdout, "")
    }

    fn hash(text: &str) -> String {
        hex(&Sha256::digest(text.as_bytes()))[..10].to_string()
    }

    const PSQL: [&str; 15] =
        ["exec", "-i", "-u", "postgres", "kiln-postgres", "psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose", "-d", "postgres"];

    #[test]
    fn names_carry_a_slug_and_a_hash_and_look_alike_work_items_never_share_one() {
        assert_eq!(role_name("WI-12").unwrap(), ROLE_12);
        assert_eq!(database_name("kiln-gate-1-a").unwrap(), format!("kiln_db_kiln_gate_1_a_{}", hash("kiln-gate-1-a")));
        // These slug alike; the hash keeps their roles, and so their databases, apart.
        let roles: Vec<String> = ["WI-12", "wi_12", "WI.12", "wi-12"].iter().map(|w| role_name(w).unwrap()).collect();
        for (i, a) in roles.iter().enumerate() {
            assert!(a.starts_with("kiln_wi_wi_12_"), "{a}");
            assert!(roles[i + 1..].iter().all(|b| a != b), "{roles:?}");
        }
        let dbs: Vec<String> = ["kiln-gate-1-a", "kiln_gate_1_a", "KILN.GATE.1.A"].iter().map(|s| database_name(s).unwrap()).collect();
        assert!(dbs[0] != dbs[1] && dbs[1] != dbs[2] && dbs[0] != dbs[2], "{dbs:?}");
        // A slug may be empty; the name still differs by its hash.
        assert_eq!(role_name("--").unwrap(), format!("kiln_wi__{}", hash("--")));
        assert_ne!(role_name("--").unwrap(), role_name("..").unwrap());
        // Long names are cut to a 30-character slug, never past 63 bytes, and never end the slug on `_`.
        let long = format!("{}-x-{}", "a".repeat(29), "b".repeat(100));
        let name = role_name(&long).unwrap();
        assert_eq!(name, format!("kiln_wi_{}_{}", "a".repeat(29), hash(&long)));
        assert!(database_name(&"ü".repeat(200)).unwrap().len() <= 63);
        for name in [role_name(&long).unwrap(), database_name(&long).unwrap(), role_name("Ä WI 12 ✓").unwrap()] {
            assert!(name.len() <= 63 && check_name(&name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_role_is_made_once_with_its_limits() {
        let fake = Fake::answering(vec![ok(""), ok("")]);
        db(&fake).ensure_role("WI-12").unwrap();
        db(&fake).ensure_role("WI-12").unwrap();
        assert_eq!(fake.count(), 2);
        let (program, args, _) = fake.calls.borrow()[0].clone();
        assert_eq!(program, "docker");
        assert_eq!(args, PSQL);
        let sql = fake.stdin(0);
        // The second call is the same: a role already there is not made again, only brought back to what it should be.
        assert_eq!(fake.stdin(1), sql);
        let quoted = format!("\"{ROLE_12}\"");
        assert!(sql.starts_with("BEGIN;\n") && sql.ends_with("COMMIT;\n"), "{sql}");
        assert!(sql.contains(&format!("pg_advisory_xact_lock(hashtext('{ROLE_12}'))")), "{sql}");
        assert_eq!(sql.matches("CREATE ROLE").count(), 1);
        assert!(sql.contains(&format!("CREATE ROLE {quoted};\nEXCEPTION WHEN duplicate_object OR unique_violation THEN NULL;")), "{sql}");
        assert!(
            sql.contains(&format!(
                "ALTER ROLE {quoted} WITH LOGIN CREATEDB NOSUPERUSER NOCREATEROLE NOREPLICATION NOBYPASSRLS CONNECTION LIMIT 20 PASSWORD '{WI_12_VERIFIER}';"
            )),
            "{sql}"
        );
        assert!(sql.contains(&format!("ALTER ROLE {quoted} RESET ALL;\nALTER ROLE {quoted} SET statement_timeout = '600s';")), "{sql}");
    }

    #[test]
    fn the_password_is_derived_and_never_in_argv() {
        let secret = SecretString::new(SECRET.into());
        assert_eq!(role_password(&secret, "WI-12"), WI_12_PASSWORD);
        assert_eq!(scram_verifier(&secret, "WI-12"), WI_12_VERIFIER);
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_ne!(role_password(&secret, "WI-13"), WI_12_PASSWORD);
        assert_ne!(role_password(&SecretString::new("another-made-up-secret".into()), "WI-12"), WI_12_PASSWORD);

        let fake = Fake::answering(vec![ok(""), ok(""), ok(""), ok(""), ok(""), ok("")]);
        let db = db(&fake);
        // Only the verifier goes to Postgres; the password itself is only ever in the sandbox's URL.
        db.ensure_role("WI-12").unwrap();
        let url = db.create_database("WI-12", "kiln-gate-1-a").unwrap();
        db.drop_database("kiln-gate-1-a").unwrap();
        db.drop_work_item("WI-12").unwrap();
        assert!(url.expose().contains(WI_12_PASSWORD));
        for (_, args, stdin) in fake.calls.borrow().iter() {
            assert_eq!(args, &PSQL, "the SQL is never in the argument vector");
            assert!(args.iter().all(|a| !a.contains(WI_12_PASSWORD) && !a.contains(SECRET)), "{args:?}");
            assert!(!stdin.as_deref().unwrap().contains(SECRET), "the secret itself never leaves Kiln");
            assert!(!stdin.as_deref().unwrap().contains(WI_12_PASSWORD), "the password is never sent, only its verifier");
        }
        assert!(fake.stdin(0).contains(WI_12_VERIFIER), "the verifier goes on stdin");
    }

    #[test]
    fn a_failure_never_echoes_the_sql_or_the_password() {
        // psql quotes the statement (`LINE 4: ...`) under some errors; none of it, nor the password, reaches the error.
        let stderr = format!(
            "psql:<stdin>:4: ERROR:  42601: syntax error at or near \"{WI_12_VERIFIER}\"\nLINE 4: ALTER ROLE \"{ROLE_12}\" PASSWORD '{WI_12_VERIFIER}';\n        ^\nLOCATION:  scanner_yyerror"
        );
        let fake = Fake::answering(vec![out(3, "", &stderr)]);
        let err = db(&fake).ensure_role("WI-12").unwrap_err();
        assert!(err.starts_with("psql in kiln-postgres exited 3: psql:<stdin>:4: ERROR:  42601: syntax error"), "{err}");
        assert!(!err.contains(WI_12_VERIFIER) && !err.contains("ALTER ROLE") && !err.contains("LINE"), "{err}");

        let fake = Fake::answering(vec![out(1, "", "Error response from daemon: No such container: kiln-postgres\n")]);
        assert_eq!(db(&fake).ensure_role("WI-12").unwrap_err(), "the Postgres container kiln-postgres is not running");

        let fake = Fake::answering(vec![Err(SandboxError::TimedOut), Err(SandboxError::TimedOut)]);
        assert_eq!(db(&fake).drop_database("kiln-gate-1-a").unwrap_err(), "psql in kiln-postgres timed out after 60s");
    }

    #[test]
    fn a_sandbox_database_is_owned_by_its_work_items_role() {
        let db_name = format!("kiln_db_kiln_gate_1_a_{}", hash("kiln-gate-1-a"));
        let fake = Fake::answering(vec![ok("")]);
        let url = db(&fake).create_database("WI-12", "kiln-gate-1-a").unwrap();
        assert_eq!(url.expose(), format!("postgres://{ROLE_12}:{WI_12_PASSWORD}@kiln-postgres:5432/{db_name}"));
        // Nobody may connect until PUBLIC has lost the right to.
        let open = format!("REVOKE ALL ON DATABASE \"{db_name}\" FROM PUBLIC;\nALTER DATABASE \"{db_name}\" ALLOW_CONNECTIONS true;\n");
        assert_eq!(fake.stdin(0), format!("CREATE DATABASE \"{db_name}\" OWNER \"{ROLE_12}\" ALLOW_CONNECTIONS false;\n{open}"));

        // A retried create: the database is there and the role owns it.
        let exists = format!("psql:<stdin>:1: ERROR:  42P04: database \"{db_name}\" already exists\nLOCATION:  createdb, dbcommands.c:1\n");
        let fake = Fake::answering(vec![out(3, "", &exists), ok(&format!("{ROLE_12}\n")), ok("")]);
        assert_eq!(db(&fake).create_database("WI-12", "kiln-gate-1-a").unwrap(), url);
        assert_eq!(fake.stdin(1), format!("SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = '{db_name}';\n"));
        assert_eq!(fake.stdin(2), open);

        // There, but another work item's: refused.
        let fake = Fake::answering(vec![out(3, "", &exists), ok("kiln_wi_wi_13_0123456789\n")]);
        let err = db(&fake).create_database("WI-12", "kiln-gate-1-a").unwrap_err();
        assert!(err.contains("does not own it"), "{err}");
        assert_eq!(fake.count(), 2);

        // Any other failure is an error.
        let fake = Fake::answering(vec![out(3, "", "psql:<stdin>:1: ERROR:  42704: role \"x\" does not exist\n")]);
        assert!(db(&fake).create_database("WI-12", "kiln-gate-1-a").unwrap_err().contains("42704"));
    }

    #[test]
    fn dropping_a_sandbox_database_ends_its_connections() {
        let db_name = format!("kiln_db_kiln_gate_1_a_{}", hash("kiln-gate-1-a"));
        let fake = Fake::answering(vec![ok(""), ok("")]);
        db(&fake).drop_database("kiln-gate-1-a").unwrap();
        assert_eq!(fake.stdin(1), format!("DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE);\n"));
    }

    #[test]
    fn dropping_a_sandbox_database_takes_the_unused_test_databases_of_its_role() {
        let db_name = format!("kiln_db_kiln_gate_1_a_{}", hash("kiln-gate-1-a"));
        // The listing is the role's own code's to fill: another sandbox's database or an odd name is not dropped from it.
        let listing = owned(&[
            "_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt",
            "kiln_db_other",
            "_sqlx_test_x\ny",
            "_sqlx_test_yXan7NftUocO6pPUAZjqlMsYD0Az4j58odfpghVDVg6UkVvzm58w",
        ]);
        let fake = Fake::answering(vec![ok(&listing), ok(""), ok(""), ok("")]);
        db(&fake).drop_database("kiln-gate-1-a").unwrap();
        let asked = fake.stdin(0);
        assert!(asked.contains(&format!("SELECT datdba FROM pg_database WHERE datname = '{db_name}'")), "{asked}");
        assert!(asked.contains("NOT EXISTS (SELECT 1 FROM pg_stat_activity"), "one in use is left: {asked}");
        // Each on its own call: one that cannot go does not keep the others.
        let drops: Vec<String> = (1..fake.count()).map(|i| fake.stdin(i)).collect();
        assert_eq!(
            drops,
            [
                format!("DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE);\n"),
                "DROP DATABASE IF EXISTS \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\";\n".to_string(),
                "DROP DATABASE IF EXISTS \"_sqlx_test_yXan7NftUocO6pPUAZjqlMsYD0Az4j58odfpghVDVg6UkVvzm58w\";\n".to_string(),
            ]
        );
    }

    #[test]
    fn a_listing_or_a_test_database_that_fails_does_not_keep_the_other_drops() {
        let fake = Fake::answering(vec![out(3, "", "psql:<stdin>:1: ERROR:  22021: invalid byte sequence\n"), ok("")]);
        let err = db(&fake).drop_database("kiln-gate-1-a").unwrap_err();
        assert!(err.contains("22021"), "{err}");
        assert!(fake.stdin(1).ends_with("WITH (FORCE);\n"), "the sandbox's own database still goes");

        let listing = owned(&["_sqlx_test_Ab", "_sqlx_test_Cd"]);
        let fake = Fake::answering(vec![ok(&listing), ok(""), out(3, "", "psql:<stdin>:1: ERROR:  55006: being accessed\n"), ok("")]);
        let err = db(&fake).drop_database("kiln-gate-1-a").unwrap_err();
        assert!(err.contains("55006") && fake.count() == 4, "{err}");
    }

    #[test]
    fn only_a_test_database_may_be_named_in_both_cases() {
        for name in ["_sqlx_test_q3nc0W8Xzz_nS", "_sqlx_test_1", "kiln_db_a_1"] {
            assert!(droppable(name), "{name}");
        }
        let long = format!("_sqlx_test_{}", "A".repeat(53));
        for name in
            ["_sqlx_test_", "_sqlx_test_a\"b", "_sqlx_test_a b", "_sqlx_test_a-b", "_sqlx_test_é", "_SQLX_TEST_a", "kiln_db_A", "kiln_wi_a", "postgres", &long]
        {
            assert!(!droppable(name), "{name}");
        }
    }

    #[test]
    fn dropping_a_work_item_drops_every_database_it_owns_then_the_role() {
        let db_name = format!("kiln_db_kiln_gate_1_a_{}", hash("kiln-gate-1-a"));
        let fake = Fake::answering(vec![
            ok(&owned(&[
                &db_name,
                "_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt",
                "_sqlx_test_yXan7NftUocO6pPUAZjqlMsYD0Az4j58odfpghVDVg6UkVvzm58w",
            ])),
            ok(""),
        ]);
        db(&fake).drop_work_item("WI-12").unwrap();
        assert_eq!(fake.count(), 2);
        let first = fake.stdin(0);
        // No new session can start, the running ones end, then the databases are listed.
        assert!(first.contains(&format!("ALTER ROLE \"{ROLE_12}\" NOLOGIN;")), "{first}");
        assert!(first.contains(&format!("PERFORM pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{ROLE_12}';")), "{first}");
        assert!(first.contains("EXCEPTION WHEN undefined_object THEN NULL;"), "a missing role is not an error: {first}");
        assert!(
            first.ends_with(&format!(
                "SELECT d.datname ~ '^(kiln_db_[a-z0-9_]+|_sqlx_test_[A-Za-z0-9_]+)$', encode(convert_to(d.datname, 'UTF8'), 'hex') \
                 FROM pg_database d JOIN pg_roles r ON r.oid = d.datdba WHERE r.rolname = '{ROLE_12}' ORDER BY 2;\n"
            )),
            "{first}"
        );
        assert_eq!(
            fake.stdin(1),
            format!(
                "DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE);\n\
                 DROP DATABASE IF EXISTS \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\" WITH (FORCE);\n\
                 DROP DATABASE IF EXISTS \"_sqlx_test_yXan7NftUocO6pPUAZjqlMsYD0Az4j58odfpghVDVg6UkVvzm58w\" WITH (FORCE);\n\
                 DROP ROLE IF EXISTS \"{ROLE_12}\";\n"
            )
        );

        // Nothing owned: only the role goes.
        let fake = Fake::answering(vec![ok(""), ok("")]);
        db(&fake).drop_work_item("WI-12").unwrap();
        assert_eq!(fake.stdin(1), format!("DROP ROLE IF EXISTS \"{ROLE_12}\";\n"));
    }

    #[test]
    fn the_sweep_drops_roles_of_work_items_kiln_no_longer_has() {
        let role_13 = role_name("WI-13").unwrap();
        let role_14 = role_name("WI-14").unwrap();
        let db_13 = database_name("kiln-gate-13-a").unwrap();
        let fake = Fake::answering(vec![
            ok(&roles(&[ROLE_12, &role_13, &role_14])),
            // WI-13: one database, then the drop.
            ok(&owned(&[&db_13])),
            ok(""),
            // WI-14: nothing owned, then the drop.
            ok(""),
            ok(""),
        ]);
        // The live work items are looked up after the roles are listed, so a role made in between is never taken for stale.
        let dropped = db(&fake)
            .sweep(|| {
                assert_eq!(fake.count(), 1, "the roles are listed first");
                live(&["WI-12"])()
            })
            .unwrap();
        assert_eq!(dropped, [db_13.clone(), role_13.clone(), role_14.clone()]);
        assert_eq!(fake.stdin(0), "SELECT encode(convert_to(rolname, 'UTF8'), 'hex') FROM pg_roles WHERE rolname ~ '^kiln_wi_[a-z0-9_]+$' ORDER BY 1;\n");
        let all: String = (0..fake.count()).map(|i| fake.stdin(i)).collect();
        assert!(!all.contains(&format!("\"{ROLE_12}\"")), "the live work item's role is untouched");
        assert!(fake.stdin(2).ends_with(&format!("DROP ROLE IF EXISTS \"{role_13}\";\n")));
        assert!(fake.stdin(4).ends_with(&format!("DROP ROLE IF EXISTS \"{role_14}\";\n")));

        // Nothing stale: nothing dropped.
        let fake = Fake::answering(vec![ok(&roles(&[ROLE_12]))]);
        assert!(db(&fake).sweep(live(&["WI-12"])).unwrap().is_empty());
        assert_eq!(fake.count(), 1);

        // A lookup that fails, or a live work item that names no role: nothing is dropped.
        let fake = Fake::answering(vec![ok(&roles(&[ROLE_12, &role_13]))]);
        assert!(db(&fake).sweep(|| Err("the store cannot be read".into())).is_err());
        assert!(db(&Fake::answering(vec![ok(&roles(&[&role_13]))])).sweep(live(&["WI-12", ""])).is_err());
        assert_eq!(fake.count(), 1);
    }

    #[test]
    fn an_unsafe_name_is_refused_before_any_sql() {
        let fake = Fake::default();
        let admin = db(&fake);
        assert!(admin.ensure_role("").is_err());
        assert!(admin.create_database("", "kiln-gate-1-a").is_err());
        assert!(admin.create_database("WI-12", "").is_err());
        assert!(admin.drop_database("").is_err());
        assert!(admin.drop_work_item("").is_err());
        assert_eq!(fake.count(), 0);
        for bad in ["", "Kiln_wi_x", "kiln_wi_x\"; DROP ROLE postgres; --", "kiln wi", &"a".repeat(64)] {
            assert!(quote_ident(bad).is_err(), "{bad:?}");
        }
        assert_eq!(quote_literal("it's"), "'it''s'");

        // A listed database Kiln does not make, or whose name it cannot quote safely, is never dropped, nor is the role.
        let odd = "kiln_db_x\"; DROP DATABASE postgres; --";
        let fake =
            Fake::answering(vec![ok(&owned(&["_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt", "KILN_DB_X", "app_data", odd])), ok("")]);
        let err = db(&fake).drop_work_item("WI-12").unwrap_err();
        assert!(err.contains("still owns databases Kiln does not drop") && err.contains("app_data"), "{err}");
        assert_eq!(fake.stdin(1), "DROP DATABASE IF EXISTS \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\" WITH (FORCE);\n");

        // The sweep touches only roles of Kiln's own shape.
        let fake = Fake::answering(vec![ok(&roles(&["postgres", "app_user", "kiln_wi_X", "kiln_wi_a\"b", "kiln_wi_a\nkiln_wi_b"]))]);
        assert!(db(&fake).sweep(live(&[])).unwrap().is_empty());
        assert_eq!(fake.count(), 1);
    }

    #[test]
    fn a_listed_name_with_a_newline_never_drops_what_follows_it() {
        // A work item's role may make databases, and may name one `y<newline>kiln_db_<another sandbox's>`. Listed one
        // name to a line, the second line would read as that other database. In hex it is one name, and not Kiln's.
        let victim = database_name("kiln-gate-13-a").unwrap();
        let crafted = format!("y\n{victim}");
        for listing in [
            owned(&["_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt", &crafted]),
            // Even if the server's pattern were fooled, the name is checked again here.
            format!("t|{}\nt|{}\n", hex(b"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt"), hex(crafted.as_bytes())),
            // A line that is not hex is not a name.
            format!("t|{}\nt|{victim}\n", hex(b"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt")),
        ] {
            let fake = Fake::answering(vec![ok(&listing), ok("")]);
            let err = db(&fake).drop_work_item("WI-12").unwrap_err();
            assert!(err.contains("still owns databases Kiln does not drop"), "{err}");
            assert_eq!(
                fake.stdin(1),
                "DROP DATABASE IF EXISTS \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\" WITH (FORCE);\n",
                "{listing}"
            );
        }
        // The same for the sweep's role listing: `kiln_wi_a<newline>kiln_wi_b` names no role Kiln drops.
        let fake = Fake::answering(vec![ok(&roles(&[&format!("kiln_wi_a\n{ROLE_12}")]))]);
        assert!(db(&fake).sweep(live(&[])).unwrap().is_empty());
        assert_eq!(fake.count(), 1);
    }

    #[test]
    fn limits_are_bounded() {
        assert!(DbLimits::new(1, 1).is_ok() && DbLimits::new(1000, 86_400).is_ok());
        for (connections, secs) in [(0, 600), (1001, 600), (20, 0), (20, 86_401), (u32::MAX, u32::MAX)] {
            assert!(DbLimits::new(connections, secs).is_err(), "{connections} {secs}");
        }
    }

    #[test]
    fn the_url_debug_hides_the_password() {
        let fake = Fake::answering(vec![ok("")]);
        let url = db(&fake).create_database("WI-12", "kiln-gate-1-a").unwrap();
        let shown = format!("{url:?}");
        assert!(!shown.contains(WI_12_PASSWORD), "{shown}");
        assert!(shown.contains(&format!("postgres://{ROLE_12}:<redacted>@kiln-postgres:5432/kiln_db_")), "{shown}");
        assert_eq!(format!("{:?}", DatabaseUrl("garbage".into())), "DatabaseUrl(\"<redacted>\")");
    }

    #[test]
    fn the_administrator_comes_from_the_sandbox_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db-secret");
        std::fs::write(&file, format!("{SECRET}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = SandboxConfig {
            image: "kiln-toolchain:2".into(),
            api_key_file: file.clone(),
            admin_token_file: file.clone(),
            db_secret_file: file.clone(),
            policy_dir: dir.path().into(),
            state_dir: dir.path().into(),
            admin_port: 47830,
            db_connection_limit: 7,
            db_statement_timeout_secs: 30,
        };
        let fake = Fake::answering(vec![ok("")]);
        let db = Db::from_config(&fake, &cfg).unwrap();
        assert_eq!(db.limits, DbLimits::new(7, 30).unwrap());
        db.ensure_role("WI-12").unwrap();
        assert!(fake.stdin(0).contains(&format!("CONNECTION LIMIT 7 PASSWORD '{WI_12_VERIFIER}'")));
        let unbounded = SandboxConfig { db_connection_limit: 0, ..cfg.clone() };
        assert!(Db::from_config(&fake, &unbounded).is_err(), "a limit out of bounds is refused");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Db::from_config(&fake, &cfg).is_err(), "a secret others can read is refused");
    }

    /// Removes the throwaway container when the live test ends, however it ends.
    struct Throwaway(String);

    impl Drop for Throwaway {
        fn drop(&mut self) {
            let _ = std::process::Command::new("docker").args(["rm", "--force", "--volumes", &self.0]).output();
        }
    }

    /// A file of `KEY=value` lines only its owner can read, for `docker --env-file`.
    fn env_file(dir: &std::path::Path, name: &str, lines: &str) -> String {
        use std::os::unix::fs::OpenOptionsExt;
        let path = dir.join(name);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).unwrap();
        std::io::Write::write_all(&mut file, lines.as_bytes()).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// Runs `sql` as the URL's role in its database, over TCP so its password is checked.
    fn as_role(container: &str, dir: &std::path::Path, url: &DatabaseUrl, sql: &str) -> ExecOutput {
        let rest = url.expose().strip_prefix("postgres://").unwrap();
        let (credentials, rest) = rest.split_once('@').unwrap();
        let (role, password) = credentials.split_once(':').unwrap();
        let database = rest.rsplit_once('/').unwrap().1;
        as_role_in(container, dir, role, password, database, sql)
    }

    /// Runs `sql` as `role` in `database`, over TCP so its password is checked; the password goes in a private env file.
    fn as_role_in(container: &str, dir: &std::path::Path, role: &str, password: &str, database: &str, sql: &str) -> ExecOutput {
        let file = env_file(
            dir,
            &format!("pg-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()),
            &format!("PGPASSWORD={password}\n"),
        );
        // The container's own address, not 127.0.0.1, which the image trusts without a password.
        let address = std::process::Command::new("docker")
            .args(["inspect", "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", container])
            .output()
            .unwrap();
        let address = String::from_utf8(address.stdout).unwrap().trim().to_string();
        assert!(!address.is_empty());
        let args: Vec<String> =
            ["exec", "-i", "--env-file", &file, container, "psql", "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-h", &address, "-U", role, "-d", database]
                .iter()
                .map(|s| s.to_string())
                .collect();
        crate::sandbox::Process.run("docker", &args, Some(sql), PSQL_TIMEOUT).unwrap()
    }

    #[test]
    #[ignore = "needs Docker and the postgres:18.7 image; makes and removes a throwaway container"]
    fn roles_and_databases_on_a_real_postgres_live() {
        let container = format!("kiln-db-live-test-{}", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let admin_env = env_file(dir.path(), "admin.env", "POSTGRES_PASSWORD=made-up-admin-password\n");
        let started =
            std::process::Command::new("docker").args(["run", "--detach", "--name", &container, "--env-file", &admin_env, "postgres:18.7"]).output().unwrap();
        let _guard = Throwaway(container.clone());
        assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
        // Ready once it answers over TCP: the server the image starts to initialise listens on its socket only.
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        while !std::process::Command::new("docker")
            .args(["exec", &container, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(std::time::Instant::now() < deadline, "postgres never became ready");
            std::thread::sleep(Duration::from_millis(500));
        }

        let db = Db::new(crate::sandbox::Process, SecretString::new(SECRET.into()), DbLimits::new(3, 20).unwrap()).in_container(&container);
        let (role_12, role_13) = (role_name("WI-12").unwrap(), role_name("WI-13").unwrap());
        // Twice, as two gates of one work item would: the second only brings the role back to what it should be.
        db.ensure_role("WI-12").unwrap();
        db.ensure_role("WI-12").unwrap();
        db.ensure_role("WI-13").unwrap();
        // Many at once, for a role not made yet: none of them fails.
        let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..6).map(|_| scope.spawn(|| db.ensure_role("WI-14"))).collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        let facts = db
            .psql(
                &format!(
                    "SELECT rolcanlogin, rolcreatedb, rolsuper, rolcreaterole, rolreplication, rolbypassrls, rolconnlimit, array_to_string(rolconfig, ',') FROM pg_roles WHERE rolname = '{role_12}';\n"
                ),
                &[],
            )
            .unwrap();
        assert_eq!(facts.trim(), "t|t|f|f|f|f|3|statement_timeout=20s");

        let url_12 = db.create_database("WI-12", "kiln-gate-1-a").unwrap();
        assert_eq!(db.create_database("WI-12", "kiln-gate-1-a").unwrap(), url_12, "a retried create is fine");
        let url_13 = db.create_database("WI-13", "kiln-gate-2-a").unwrap();
        let err = db.create_database("WI-13", "kiln-gate-1-a").unwrap_err();
        assert!(err.contains("does not own it"), "{err}");
        let owner =
            db.psql(&format!("SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = '{}';\n", database_name("kiln-gate-1-a").unwrap()), &[]).unwrap();
        assert_eq!(owner.trim(), role_12);

        // The role reaches its own database, with its limits, and nothing it should not.
        let own = as_role(&container, dir.path(), &url_12, "CREATE TABLE t (x int); INSERT INTO t VALUES (1); SELECT x FROM t; SHOW statement_timeout;\n");
        assert_eq!((own.status, own.stdout.trim()), (0, "1\n20s"), "{}", own.stderr);
        let db_13 = database_name("kiln-gate-2-a").unwrap();
        let password_12 = role_password(&SecretString::new(SECRET.into()), "WI-12");
        let other = as_role_in(&container, dir.path(), &role_12, &password_12, &db_13, "SELECT 1;\n");
        assert_ne!(other.status, 0);
        assert!(other.stderr.contains("permission denied for database"), "{}", other.stderr);
        let wrong = as_role_in(&container, dir.path(), &role_12, "made-up-wrong-password", &database_name("kiln-gate-1-a").unwrap(), "SELECT 1;\n");
        assert!(wrong.stderr.contains("password authentication failed"), "{}", wrong.stderr);
        let make_role = as_role(&container, dir.path(), &url_12, "CREATE ROLE kiln_wi_sneaky;\n");
        assert!(make_role.stderr.contains("permission denied to create role"), "NOCREATEROLE holds: {}", make_role.stderr);
        // As `#[sqlx::test]` does: the role may make databases, which drop_work_item drops with it.
        let sqlx = as_role(&container, dir.path(), &url_12, "CREATE DATABASE \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\";\n");
        assert_eq!(sqlx.status, 0, "{}", sqlx.stderr);
        let own_13 = as_role(&container, dir.path(), &url_13, "SELECT 1;\n");
        assert_eq!((own_13.status, own_13.stdout.trim()), (0, "1"), "{}", own_13.stderr);

        // What a sandbox's code sets on its role, for every database or for its own, does not reach the item's next sandbox.
        let db_12 = database_name("kiln-gate-1-a").unwrap();
        let sets = format!(
            "ALTER ROLE CURRENT_USER SET search_path = 'planted';\nALTER ROLE CURRENT_USER SET statement_timeout = 0;\n\
             ALTER ROLE CURRENT_USER IN DATABASE {db_12} SET work_mem = '1MB';\n"
        );
        let set = as_role(&container, dir.path(), &url_12, &sets);
        assert_eq!(set.status, 0, "{}", set.stderr);
        let show = "SHOW search_path;\nSHOW statement_timeout;\nSHOW work_mem;\n";
        assert_eq!(as_role(&container, dir.path(), &url_12, show).stdout, "planted\n0\n1MB\n", "they hold until the role is ensured again");
        db.ensure_role("WI-12").unwrap();
        let next = db.create_database("WI-12", "kiln-gate-3-a").unwrap();
        assert_eq!(as_role(&container, dir.path(), &next, show).stdout, "\"$user\", public\n20s\n4MB\n");
        // A setting for one database is kept by that database's own id, so it can reach no other, and goes with it.
        let settings = |what: &str| {
            let sql = format!("SELECT count(*) FROM pg_db_role_setting s JOIN pg_roles r ON r.oid = s.setrole WHERE rolname = '{role_12}' AND {what};\n");
            db.psql(&sql, &[]).unwrap().trim().to_string()
        };
        assert_eq!(settings("setdatabase <> 0"), "1");
        db.drop_database("kiln-gate-1-a").unwrap();
        assert_eq!(settings("setdatabase <> 0"), "0");
        assert_eq!(db.create_database("WI-12", "kiln-gate-1-a").unwrap(), url_12);
        assert_eq!(as_role(&container, dir.path(), &url_12, show).stdout, "\"$user\", public\n20s\n4MB\n");

        // A sandbox's test databases go with it, or another item's tests of the same names could not be made.
        let made = as_role(&container, dir.path(), &url_12, "CREATE DATABASE \"_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt\";\n");
        assert_eq!(made.status, 0, "{}", made.stderr);
        let url_6 = db.create_database("WI-13", "kiln-gate-6-a").unwrap();
        let made = as_role(&container, dir.path(), &url_6, "CREATE DATABASE \"_sqlx_test_yXan7NftUocO6pPUAZjqlMsYD0Az4j58odfpghVDVg6UkVvzm58w\";\n");
        assert_eq!(made.status, 0, "{}", made.stderr);
        db.drop_database("kiln-gate-6-a").unwrap();
        let tests_left = db.psql("SELECT string_agg(datname, ',') FROM pg_database WHERE starts_with(datname, '_sqlx_test_');\n", &[]).unwrap();
        assert_eq!(tests_left.trim(), "_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt", "WI-13's is gone, and WI-12's stays");

        // A session still open in the work item's database does not stop the drop.
        let sleeper_env = env_file(dir.path(), "sleeper.env", &format!("PGPASSWORD={password_12}\n"));
        let sleeper = std::process::Command::new("docker")
            .args([
                "exec",
                "--detach",
                "--env-file",
                &sleeper_env,
                &container,
                "psql",
                "-h",
                "127.0.0.1",
                "-U",
                &role_12,
                "-d",
                &db_12,
                "-c",
                "SELECT pg_sleep(15)",
            ])
            .output()
            .unwrap();
        assert!(sleeper.status.success());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while db.psql(&format!("SELECT count(*) FROM pg_stat_activity WHERE usename = '{role_12}';\n"), &[]).unwrap().trim() == "0" {
            assert!(std::time::Instant::now() < deadline, "the sleeper never connected");
            std::thread::sleep(Duration::from_millis(200));
        }

        db.drop_work_item("WI-12").unwrap();
        let left = db.psql(&format!("SELECT count(*) FROM pg_roles WHERE rolname = '{role_12}';\nSELECT string_agg(datname, ',') FROM pg_database WHERE datname IN ('{db_12}', '_sqlx_test_7Mc_utafiG4xTd0mvx3Bls1YA45k3mciF0UQ9fEd6_MCQdEiF_Qt');\n"), &[]).unwrap();
        assert_eq!(left, "0\n\n", "the role and every database it owned are gone");
        db.drop_work_item("WI-12").unwrap();
        db.drop_database("kiln-gate-1-a").unwrap();

        // A role names a database `y<newline><WI-13's database>`: dropping that role never drops WI-13's database.
        db.ensure_role("WI-15").unwrap();
        let url_15 = db.create_database("WI-15", "kiln-gate-5-a").unwrap();
        let crafted = format!("y\n{db_13}");
        let made = as_role(&container, dir.path(), &url_15, &format!("CREATE DATABASE \"{crafted}\";\n"));
        assert_eq!(made.status, 0, "{}", made.stderr);
        let err = db.drop_work_item("WI-15").unwrap_err();
        assert!(err.contains("still owns databases Kiln does not drop"), "{err}");
        let role_15 = role_name("WI-15").unwrap();
        let db_15 = database_name("kiln-gate-5-a").unwrap();
        let state = db
            .psql(
                &format!(
                    "SELECT count(*) FROM pg_database WHERE datname = '{db_13}';\nSELECT count(*) FROM pg_database WHERE datname = '{db_15}';\n\
                     SELECT count(*) FROM pg_roles WHERE rolname = '{role_15}';\n"
                ),
                &[],
            )
            .unwrap();
        assert_eq!(state, "1\n0\n1\n", "WI-13's database survives, WI-15's own is gone, and its role is kept");
        db.psql(&format!("DROP DATABASE \"{crafted}\";\n"), &[]).unwrap();
        db.drop_work_item("WI-15").unwrap();

        // WI-13 and WI-14 are stale now; WI-12's and WI-15's roles are already gone, and `postgres` is never touched.
        let dropped = db.sweep(|| Ok(LiveWorkItems::from_lookup(vec!["WI-12".to_string()]))).unwrap();
        assert_eq!(dropped, [db_13.clone(), role_13.clone(), role_name("WI-14").unwrap()]);
        let roles = db.psql("SELECT string_agg(rolname, ',') FROM pg_roles WHERE starts_with(rolname, 'kiln_');\nSELECT count(*) FROM pg_roles WHERE rolname = 'postgres';\n", &[]).unwrap();
        assert_eq!(roles, "\n1\n");
    }
}
