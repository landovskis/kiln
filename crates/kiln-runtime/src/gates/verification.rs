//! Product-owned recipes, executed only inside Kiln's sandbox.
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::sandbox::{CLONE, Stop};
use crate::sandbox::runner::describe;
use crate::sandbox::{ExecOutput, ExecUser, Network, Sandbox, SandboxError, SandboxSpec};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Environment {
    #[serde(skip)]
    pub repo: String,
    pub image: Option<String>,
    pub provision_script: Option<PathBuf>,
    pub cache_inputs: Vec<String>,
    pub registries: Vec<String>,
    pub fetch: Vec<Vec<String>>,
    pub build: Vec<Vec<String>>,
    pub test: Vec<String>,
    pub verify: Vec<String>,
    pub checked_bazel: Option<CheckedBazel>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckedBazel {
    pub hubs: [String; 3],
    pub web_platform: String,
}

impl Environment {
    pub fn network(&self) -> Network {
        if self.registries.is_empty() { Network::None } else { Network::Registries(self.registries.clone()) }
    }
    /// A job may use only the registries also configured for gates by the operator.
    pub fn job_network(&self, allowed: &[String]) -> Network {
        let hosts: Vec<_> = allowed.iter().filter(|h| self.registries.contains(h)).cloned().collect();
        if hosts.is_empty() { Network::None } else { Network::Registries(hosts) }
    }

    pub fn load(factory: &Path, repo: &str) -> Result<Self, String> {
        let path = factory.join("verification.toml");
        if !path.symlink_metadata().map_err(|e| format!("{}: {e}", path.display()))?.is_file() {
            return Err(format!("{} must be a regular file in the product factory", path.display()));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut profile = Self::parse(&text, repo).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some(script) = &mut profile.provision_script {
            let file = factory.join(&*script).canonicalize().map_err(|e| format!("verification provision script: {e}"))?;
            if !file.starts_with(factory) || !file.is_file() {
                return Err("verification provision script must be a file inside the factory".into());
            }
            *script = file;
        }
        Ok(profile)
    }

    fn parse(text: &str, repo: &str) -> Result<Self, String> {
        let mut profile: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        profile.repo = repo.to_owned();
        let relative = |p: &Path| !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
        if profile.cache_inputs.iter().any(|p| !relative(Path::new(p))) || profile.provision_script.as_deref().is_some_and(|p| !relative(p)) {
            return Err("expected relative cache inputs and provision script".into());
        }
        if profile.image.as_ref().is_some_and(|s| !crate::config::valid_image(s)) {
            return Err("invalid toolchain image".into());
        }
        if profile.registries.iter().any(|h| !crate::config::valid_host(h)) {
            return Err("invalid verification registry".into());
        }
        if let Some(bazel) = &profile.checked_bazel {
            if bazel.hubs.iter().any(|hub| hub.is_empty() || !hub.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
                || !bazel.web_platform.starts_with("--platforms=//")
            {
                return Err("invalid Bazel hub or web platform".into());
            }
            for command in &profile.fetch {
                let args: Vec<_> = command.iter().map(String::as_str).collect();
                if !matches!(args.as_slice(), ["bazel", "fetch", ..] | ["bazel", "build", "--nobuild", ..]) || args.contains(&"--build") {
                    return Err("checked Bazel fetch requires bazel fetch or bazel build --nobuild".into());
                }
            }
        }
        for command in profile.fetch.iter().chain(&profile.build).chain([&profile.test, &profile.verify]) {
            if command.first().is_none_or(|s| s.trim().is_empty()) || command.iter().any(|s| s.contains('\0')) {
                return Err("expected a command with a non-empty program".into());
            }
        }
        Ok(profile)
    }
}

#[cfg(test)]
pub(crate) static CITYLOOM: std::sync::LazyLock<Environment> =
    std::sync::LazyLock::new(|| Environment::parse(include_str!("../../factory/cityloom/verification.toml"), "landovskis/cityloom").unwrap());

pub(crate) struct GateRequest<'a> {
    pub sandbox: &'a dyn Sandbox,
    pub name: &'a str,
    pub uid: u32,
    pub env: &'a [(String, String)],
    pub args: &'a [String],
    pub timeout: Duration,
}

impl GateRequest<'_> {
    fn run(self, program: &[String]) -> Result<ExecOutput, SandboxError> {
        let command = [program, self.args].concat();
        self.sandbox.exec(self.name, ExecUser::Uid(self.uid), self.env, Some(CLONE), &command, self.timeout)
    }
}

/// Builds the trusted base image and runs product gates in isolated job sandboxes.
pub(crate) trait VerificationService: std::fmt::Debug {
    fn environment(&self) -> &Environment;
    /// The commit of main that `head` (with `None`, the HEAD of `workspace`) forked from, as `main` (the main checkout)
    /// has main: the base of the job's fetch, and the commit its image is of.
    fn base_of(&self, main: &Path, workspace: &Path, head: Option<&str>) -> Result<String, String>;
    /// The tag of the warm image of `base`, built first when there is none (`ensure`).
    fn build(&self, sandbox: &dyn Sandbox, main: &Path, base: &str, cpus: u32, memory: &str, uid: u32) -> Result<String, String>;
    fn exists(&self, tag: &str) -> bool;
    fn test(&self, request: GateRequest<'_>) -> Result<ExecOutput, SandboxError> {
        request.run(&self.environment().test)
    }
    fn verify(&self, request: GateRequest<'_>) -> Result<ExecOutput, SandboxError> {
        request.run(&self.environment().verify)
    }
    fn release(&self, sandbox: &dyn Sandbox, name: &str) -> Result<(), SandboxError> {
        sandbox.remove(name)
    }

    /// Creates `spec`'s sandbox from the warm image of `base`, which `spec.image` is set to. An image that another job's
    /// pruning removed between `ensure` and the create is made again, once.
    fn provision(&self, sandbox: &dyn Sandbox, main: &Path, base: &str, uid: u32, spec: &mut SandboxSpec) -> Result<(), Stop> {
        let mut again = true;
        loop {
            let tag = self
                .build(sandbox, main, base, spec.cpus, &spec.memory, uid)
                .map_err(|why| if why == Stop::Interrupted.to_string() { Stop::Interrupted } else { Stop::Failed(why) })?;
            spec.image = Some(tag.clone());
            let Err(e) = sandbox.create(spec) else { return Ok(()) };
            // A failed create may still have left something behind.
            let _ = self.release(sandbox, &spec.name);
            if e == SandboxError::Interrupted {
                return Err(Stop::Interrupted);
            }
            if !again || self.exists(&tag) {
                return Err(Stop::Failed(format!("the sandbox could not be created: {}", describe(&e))));
            }
            again = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_invalid_profiles_do_not_fall_back_to_cityloom() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Environment::load(dir.path(), "other/repo").unwrap_err().contains("verification.toml"));
        let src = include_str!("../../factory/cityloom/verification.toml");
        for invalid in [
            src.replace(".bazelversion", "../escape"),
            src.replace("test = [", "test = [] #"),
            src.replace("build =", "typo ="),
            src.replace("--nobuild", "--build"),
            format!("image='--invalid'\n{src}"),
            format!("provision_script='/outside'\n{src}"),
        ] {
            assert!(Environment::parse(&invalid, "other/repo").is_err());
        }
    }
}
