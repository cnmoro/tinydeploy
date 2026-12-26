//! Converts Jenkins freestyle jobs into tinydeploy job files.

use crate::config::{Credential, CredentialRef, Dur, Job, Poll, Step, Triggers};
use crate::util::{self, Context, Result};
use roxmltree::{Document, Node};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Options {
    pub agent: String,
    pub enable: bool,
}

#[derive(Default)]
pub struct Report {
    pub written: Vec<String>,
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
    pub secrets: BTreeSet<String>,
}

fn child<'a>(node: Node<'a, 'a>, tag: &str) -> Option<Node<'a, 'a>> {
    node.children().find(|c| c.has_tag_name(tag))
}

fn text(node: Node, tag: &str) -> String {
    node.descendants()
        .find(|c| c.has_tag_name(tag))
        .and_then(|c| c.text())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn short(tag: &str) -> &str {
    tag.rsplit('.').next().unwrap_or(tag)
}

/// Jenkins writes XML 1.1, with references to control characters.
fn sanitize(xml: &str) -> String {
    let body = match xml.trim_start().strip_prefix("<?xml") {
        Some(rest) => rest.split_once("?>").map_or("", |(_, b)| b),
        None => xml,
    };
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find("&#") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';').filter(|&e| e < 10) else {
            out.push_str("&#");
            rest = &rest[2..];
            continue;
        };
        let code = &rest[2..end];
        let value = match code.strip_prefix('x') {
            Some(h) => u32::from_str_radix(h, 16).ok(),
            None => code.parse().ok(),
        };
        if value.is_some_and(|v| v >= 0x20 || v == 9 || v == 10) {
            out.push_str(&rest[..=end]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn tidy_script(script: &str) -> String {
    let mut out = String::new();
    for line in script.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let trimmed = line.trim_end();
        // Keep the space after a final backslash, which would otherwise continue the line.
        out.push_str(if trimmed.ends_with('\\') {
            line
        } else {
            trimmed
        });
        out.push('\n');
    }
    out
}

/// Turns an SCM polling schedule into an interval.
pub fn poll_interval(spec: &str) -> Option<u64> {
    let line = spec
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() != 5 || f[2..] != ["*", "*", "*"] {
        return None;
    }
    let step = |s: &str| {
        s.split_once('/').and_then(|(base, n)| {
            (base == "*" || base == "H")
                .then(|| n.parse::<u64>().ok())
                .flatten()
        })
    };
    match (f[0], f[1]) {
        ("*", "*") => Some(60),
        (m, "*") if step(m).is_some() => step(m).map(|n| n * 60),
        (_, "*") => Some(3600),
        (_, h) if step(h).is_some() => step(h).map(|n| n * 3600),
        _ => Some(86_400),
    }
}

/// Replaces Jenkins' `H` (hashed value) with a fixed one.
fn timer_cron(spec: &str) -> Option<String> {
    let line = spec
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let fields: Vec<String> = line
        .split_whitespace()
        .enumerate()
        .map(|(i, f)| {
            let first = if i == 2 || i == 3 { "1" } else { "0" };
            match f.strip_prefix('H') {
                Some("") => first.to_string(),
                Some(rest) if rest.starts_with('/') => format!("*{rest}"),
                Some(rest) if rest.starts_with('(') => rest
                    .trim_start_matches('(')
                    .split(['-', ')'])
                    .next()
                    .unwrap_or(first)
                    .to_string(),
                _ => f.to_string(),
            }
        })
        .collect();
    let cron = fields.join(" ");
    crate::cron::Cron::parse(&cron).ok().map(|_| cron)
}

fn secret_name(id: &str, suffix: &str, report: &mut Report) -> String {
    let base = util::slug(id);
    let name = if suffix.is_empty() {
        base
    } else {
        format!("{base}-{suffix}")
    };
    report.secrets.insert(name.clone());
    format!("secret:{name}")
}

fn convert(
    xml: &str,
    full_name: &str,
    options: &Options,
    report: &mut Report,
) -> Result<Option<Job>> {
    let clean = sanitize(xml);
    let doc = Document::parse(&clean).context("invalid XML")?;
    let root = doc.root_element();
    if root.tag_name().name() != "project" {
        let kind = short(root.tag_name().name());
        if kind == "Folder" {
            return Ok(None);
        }
        report.skipped.push(format!(
            "{full_name}: job type '{kind}' must be converted by hand"
        ));
        return Ok(None);
    }
    let name = util::slug(full_name);
    let mut notes = Vec::new();
    let scm = child(root, "scm");
    let remote = scm.and_then(|s| {
        s.descendants()
            .find(|n| n.has_tag_name("hudson.plugins.git.UserRemoteConfig"))
    });
    let repo = remote.map(|r| text(r, "url")).unwrap_or_default();
    if repo.is_empty() {
        report
            .skipped
            .push(format!("{full_name}: no Git repository"));
        return Ok(None);
    }
    let branch = scm
        .and_then(|s| {
            s.descendants()
                .find(|n| n.has_tag_name("hudson.plugins.git.BranchSpec"))
        })
        .map(|b| text(b, "name"))
        .unwrap_or_default();
    let branch = branch
        .trim_start_matches("*/")
        .trim_start_matches("refs/heads/")
        .trim_start_matches("origin/");
    let branch = if branch.is_empty() || branch.contains('*') {
        notes.push(format!(
            "branch '{branch}' is not a single branch; using 'main'"
        ));
        "main".to_string()
    } else {
        branch.to_string()
    };

    let credential_id = remote.map(|r| text(r, "credentialsId")).unwrap_or_default();
    let credential = (!credential_id.is_empty()).then(|| {
        CredentialRef::Inline(Credential {
            username: secret_name(&credential_id, "username", report),
            password: secret_name(&credential_id, "password", report),
        })
    });

    let mut env = BTreeMap::new();
    for binding in root
        .descendants()
        .filter(|n| n.has_tag_name("bindings"))
        .flat_map(|b| b.children().filter(Node::is_element))
    {
        let id = text(binding, "credentialsId");
        match short(binding.tag_name().name()) {
            "UsernamePasswordMultiBinding" => {
                env.insert(
                    text(binding, "usernameVariable"),
                    secret_name(&id, "username", report),
                );
                env.insert(
                    text(binding, "passwordVariable"),
                    secret_name(&id, "password", report),
                );
            }
            "StringBinding" => {
                env.insert(text(binding, "variable"), secret_name(&id, "", report));
            }
            "UsernamePasswordBinding" => {
                env.insert(
                    text(binding, "variable"),
                    secret_name(&id, "userpass", report),
                );
            }
            other => notes.push(format!("credential binding '{other}' was not converted")),
        }
    }

    let mut triggers = Triggers {
        webhook: false,
        poll: Some(Poll::Enabled(false)),
        cron: None,
        adaptive: None,
        poll_max: None,
        merge_requests: false,
    };
    for trigger in child(root, "triggers")
        .into_iter()
        .flat_map(|t| t.children().filter(Node::is_element))
    {
        let spec = text(trigger, "spec");
        match short(trigger.tag_name().name()) {
            "SCMTrigger" => {
                triggers.webhook = true;
                let interval = poll_interval(&spec).unwrap_or_else(|| {
                    notes.push(format!("polling schedule '{spec}' became every 5m"));
                    300
                });
                triggers.poll = Some(Poll::Every(Dur(interval)));
            }
            "GitLabPushTrigger" | "GitHubPushTrigger" => triggers.webhook = true,
            "TimerTrigger" => {
                triggers.cron = timer_cron(&spec);
                if triggers.cron.is_none() {
                    notes.push(format!("schedule '{spec}' was not converted"));
                }
            }
            other => notes.push(format!("trigger '{other}' was not converted")),
        }
    }

    for parameter in root
        .descendants()
        .filter(|n| n.has_tag_name("parameterDefinitions"))
        .flat_map(|p| p.children().filter(Node::is_element))
    {
        let key = text(parameter, "name");
        notes.push(format!(
            "build parameter '{key}' became a fixed environment variable"
        ));
        env.insert(key, text(parameter, "defaultValue"));
    }

    let mut steps = Vec::new();
    for builder in child(root, "builders")
        .into_iter()
        .flat_map(|b| b.children().filter(Node::is_element))
    {
        let kind = short(builder.tag_name().name());
        if kind != "Shell" {
            notes.push(format!("build step '{kind}' was not converted"));
            continue;
        }
        let script = tidy_script(
            builder
                .children()
                .find(|c| c.has_tag_name("command"))
                .and_then(|c| c.text())
                .unwrap_or(""),
        );
        if script.trim().is_empty() {
            continue;
        }
        steps.push(Step {
            name: format!("shell {}", steps.len() + 1),
            // Jenkins runs a script without shebang with `sh -xe`.
            shell: (!script.starts_with("#!")).then(|| "sh -xe".to_string()),
            run: script,
            ..Default::default()
        });
    }
    if steps.is_empty() {
        report.skipped.push(format!("{full_name}: no shell step"));
        return Ok(None);
    }
    for publisher in child(root, "publishers")
        .into_iter()
        .flat_map(|p| p.children().filter(Node::is_element))
    {
        notes.push(format!(
            "post-build action '{}' was not converted",
            short(publisher.tag_name().name())
        ));
    }
    let keep_runs = root
        .descendants()
        .find(|n| n.has_tag_name("numToKeep"))
        .and_then(|n| n.text()?.parse::<i64>().ok())
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0);
    let project = full_name
        .split_once(" - ")
        .map(|(p, _)| util::slug(p))
        .unwrap_or_default();

    report
        .notes
        .extend(notes.into_iter().map(|n| format!("{name}: {n}")));
    Ok(Some(Job {
        name,
        title: full_name.to_string(),
        description: child(root, "description")
            .and_then(|d| d.text())
            .unwrap_or("")
            .trim()
            .to_string(),
        project,
        enabled: options.enable,
        agent: options.agent.clone(),
        repo,
        branch,
        credential,
        triggers,
        watch: Vec::new(),
        env,
        locks: Vec::new(),
        timeout: None,
        deploy: None,
        test: Vec::new(),
        reports: Vec::new(),
        steps,
        verify: None,
        post: Default::default(),
        pipeline_file: None,
        notify: None,
        keep_runs,
    }))
}

/// Jobs below `home/jobs`, including those inside folders.
fn find_jobs(home: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(home.join("jobs"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for dir in entries {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let full = format!("{prefix}{name}");
        if dir.join("config.xml").is_file() {
            out.push((full.clone(), dir.join("config.xml")));
        }
        find_jobs(&dir, &format!("{full} - "), out);
    }
}

pub fn import(home: &Path, out_dir: &Path, options: &Options) -> Result<Report> {
    let mut jobs = Vec::new();
    find_jobs(home, "", &mut jobs);
    if jobs.is_empty() {
        return Err(format!("no jobs found under {}/jobs", home.display()));
    }
    fs::create_dir_all(out_dir).context("creating output directory")?;
    let mut report = Report::default();
    for (name, config) in jobs {
        let converted = fs::read_to_string(&config)
            .context("cannot read")
            .and_then(|xml| convert(&xml, &name, options, &mut report));
        match converted {
            Ok(Some(job)) => {
                let path = out_dir.join(format!("{}.yml", job.name));
                if path.exists() {
                    report
                        .skipped
                        .push(format!("{name}: {} already exists", path.display()));
                    continue;
                }
                let yaml = serde_yaml_ng::to_string(&job).context("encoding job")?;
                let header = "# Imported from Jenkins. Review it, then disable the Jenkins job before enabling this one.\n";
                util::write_atomic(&path, format!("{header}{yaml}").as_bytes(), 0o640)?;
                report.written.push(job.name);
            }
            Ok(None) => {}
            Err(e) => report.skipped.push(format!("{name}: {e}")),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version='1.1' encoding='UTF-8'?>
<project>
  <description>Deploys the shop</description>
  <properties><jenkins.model.BuildDiscarderProperty><strategy class="hudson.tasks.LogRotator">
    <numToKeep>10</numToKeep></strategy></jenkins.model.BuildDiscarderProperty></properties>
  <scm class="hudson.plugins.git.GitSCM">
    <userRemoteConfigs><hudson.plugins.git.UserRemoteConfig>
      <url>https://git.example.com/group/shop.git</url><credentialsId>git-user</credentialsId>
    </hudson.plugins.git.UserRemoteConfig></userRemoteConfigs>
    <branches><hudson.plugins.git.BranchSpec><name>*/develop</name></hudson.plugins.git.BranchSpec></branches>
  </scm>
  <triggers><hudson.triggers.SCMTrigger><spec>H/30 * * * *</spec></hudson.triggers.SCMTrigger></triggers>
  <builders><hudson.tasks.Shell><command>cd /srv/shop&#xd;
docker compose up -d   &#x1b;</command></hudson.tasks.Shell></builders>
  <buildWrappers><org.jenkinsci.plugins.credentialsbinding.impl.SecretBuildWrapper><bindings>
    <org.jenkinsci.plugins.credentialsbinding.impl.UsernamePasswordMultiBinding>
      <credentialsId>git-user</credentialsId><usernameVariable>GIT_USER</usernameVariable>
      <passwordVariable>GIT_PASS</passwordVariable>
    </org.jenkinsci.plugins.credentialsbinding.impl.UsernamePasswordMultiBinding>
  </bindings></org.jenkinsci.plugins.credentialsbinding.impl.SecretBuildWrapper></buildWrappers>
</project>"#;

    #[test]
    fn freestyle_job() {
        let mut report = Report::default();
        let options = Options {
            agent: "local".into(),
            enable: false,
        };
        let job = convert(XML, "Shop - Web API", &options, &mut report)
            .unwrap()
            .unwrap();
        assert_eq!(
            (job.name.as_str(), job.project.as_str(), job.branch.as_str()),
            ("shop-web-api", "shop", "develop")
        );
        assert!(!job.enabled && job.triggers.webhook);
        assert_eq!(job.keep_runs, Some(10));
        assert_eq!(job.env["GIT_PASS"], "secret:git-user-password");
        assert_eq!(job.steps[0].run, "cd /srv/shop\ndocker compose up -d\n");
        assert_eq!(job.steps[0].shell.as_deref(), Some("sh -xe"));
        assert_eq!(report.secrets.len(), 2);
        let yaml = serde_yaml_ng::to_string(&job).unwrap();
        assert!(
            yaml.contains("poll: 30m") && yaml.contains("run: |"),
            "{yaml}"
        );
        serde_yaml_ng::from_str::<Job>(&yaml).unwrap();
    }

    #[test]
    fn schedules() {
        assert_eq!(poll_interval("H/5 * * * *"), Some(300));
        assert_eq!(poll_interval("H * * * *"), Some(3600));
        assert_eq!(poll_interval("H H/2 * * *"), Some(7200));
        assert_eq!(poll_interval("H 3 * * 1"), None);
        assert_eq!(timer_cron("H H(2-4) * * 1-5").unwrap(), "0 2 * * 1-5");
    }
}
