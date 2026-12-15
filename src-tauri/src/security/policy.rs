use crate::model::{
    protected_rule_words, CommandPolicy, RuntimeSettings, LEGACY_DIAGNOSTIC_COMMANDS,
};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::BTreeSet;
use tree_sitter::{Node, Parser};

const MAX_SOURCE_BYTES: usize = 16384;
const MAX_SYNTAX_DEPTH: usize = 128;
const MAX_NESTING: usize = 8;
const MAX_REPORTED_COMMANDS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    RequireApproval,
    Deny,
}

#[derive(Clone, Serialize, Debug, PartialEq, Eq)]
pub struct RuleMatch {
    pub source: &'static str,
    pub command: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
}

#[derive(Clone, Serialize, Debug)]
pub struct Assessment {
    pub decision: Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<&'static str>,
    pub matched_rules: Vec<RuleMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<&'static str>,

    pub uncertain: bool,
    pub commands: Vec<String>,
}

fn is_empty_slice<T>(value: &[T]) -> bool {
    value.is_empty()
}

impl Assessment {
    fn denial(reason: impl Into<String>) -> Self {
        Self {
            decision: Decision::Deny,
            reason: Some(reason.into()),
            risk: None,
            matched_rules: vec![],
            next_action: None,
            uncertain: false,
            commands: vec![],
        }
    }
}

#[derive(Clone, Serialize, Debug)]
pub struct BuiltinRule {
    pub id: &'static str,
    pub command: &'static str,

    #[serde(skip_serializing_if = "is_empty_slice")]
    pub arguments: &'static [&'static str],
    pub reason: &'static str,
}

pub const BUILTIN_RULES: &[BuiltinRule] = &[
    BuiltinRule {
        id: "rm",
        command: "rm",
        arguments: &[],
        reason: "Deletes files or directories; data may be unrecoverable",
    },
    BuiltinRule {
        id: "unlink",
        command: "unlink",
        arguments: &[],
        reason: "Removes a filesystem entry",
    },
    BuiltinRule {
        id: "rmdir",
        command: "rmdir",
        arguments: &[],
        reason: "Removes directories",
    },
    BuiltinRule {
        id: "shred",
        command: "shred",
        arguments: &[],
        reason: "Overwrites file contents irrecoverably",
    },
    BuiltinRule {
        id: "truncate",
        command: "truncate",
        arguments: &[],
        reason: "Can discard file contents",
    },
    BuiltinRule {
        id: "dd",
        command: "dd",
        arguments: &[],
        reason: "Can overwrite disks, devices or files",
    },
    BuiltinRule {
        id: "mkswap",
        command: "mkswap",
        arguments: &[],
        reason: "Reformats a swap device",
    },
    BuiltinRule {
        id: "wipefs",
        command: "wipefs",
        arguments: &[],
        reason: "Erases filesystem signatures",
    },
    BuiltinRule {
        id: "fdisk",
        command: "fdisk",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "sfdisk",
        command: "sfdisk",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "cfdisk",
        command: "cfdisk",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "parted",
        command: "parted",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "gdisk",
        command: "gdisk",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "sgdisk",
        command: "sgdisk",
        arguments: &[],
        reason: "Modifies disk partitions",
    },
    BuiltinRule {
        id: "shutdown",
        command: "shutdown",
        arguments: &[],
        reason: "Powers off or restarts the machine",
    },
    BuiltinRule {
        id: "reboot",
        command: "reboot",
        arguments: &[],
        reason: "Restarts the machine",
    },
    BuiltinRule {
        id: "halt",
        command: "halt",
        arguments: &[],
        reason: "Stops the machine",
    },
    BuiltinRule {
        id: "poweroff",
        command: "poweroff",
        arguments: &[],
        reason: "Powers off the machine",
    },
    BuiltinRule {
        id: "init",
        command: "init",
        arguments: &[],
        reason: "Changes the system runlevel",
    },
    BuiltinRule {
        id: "telinit",
        command: "telinit",
        arguments: &[],
        reason: "Changes the system runlevel",
    },
    BuiltinRule {
        id: "kill",
        command: "kill",
        arguments: &[],
        reason: "Terminates processes",
    },
    BuiltinRule {
        id: "killall",
        command: "killall",
        arguments: &[],
        reason: "Terminates processes by name",
    },
    BuiltinRule {
        id: "pkill",
        command: "pkill",
        arguments: &[],
        reason: "Terminates processes by pattern",
    },
    BuiltinRule {
        id: "chroot",
        command: "chroot",
        arguments: &[],
        reason: "Changes the filesystem root and executes a command",
    },
    BuiltinRule {
        id: "find",
        command: "find",
        arguments: &["-delete", "-exec", "-execdir", "-ok", "-okdir"],
        reason: "find may delete files or execute commands",
    },
    BuiltinRule {
        id: "systemctl",
        command: "systemctl",
        arguments: &["reboot", "poweroff", "halt", "rescue", "emergency"],
        reason: "System power or rescue state changes",
    },
];

pub const MKFS_RULE_ID: &str = "mkfs";

pub fn builtin_rules() -> &'static [BuiltinRule] {
    BUILTIN_RULES
}

pub fn is_builtin_rule_id(id: &str) -> bool {
    id == MKFS_RULE_ID || BUILTIN_RULES.iter().any(|rule| rule.id == id)
}

pub fn builtin_rule_label(rule: &BuiltinRule) -> String {
    if rule.arguments.is_empty() {
        rule.command.to_string()
    } else {
        format!("{} {}", rule.command, rule.arguments.join(" / "))
    }
}

pub fn requires_manual_approval(assessment: &Assessment) -> bool {
    assessment.uncertain
        || assessment.matched_rules.iter().any(|rule| {
            rule.source == "analysis"
                || rule.rule_id.as_deref().is_some_and(|id| {
                    matches!(
                        id,
                        "mkfs"
                            | "dd"
                            | "wipefs"
                            | "mkswap"
                            | "fdisk"
                            | "sfdisk"
                            | "cfdisk"
                            | "parted"
                            | "gdisk"
                            | "sgdisk"
                            | "shutdown"
                            | "reboot"
                            | "halt"
                            | "poweroff"
                            | "init"
                            | "telinit"
                            | "chroot"
                    )
                })
        })
}

#[derive(Default)]
struct Analysis {
    commands: Vec<String>,
    matches: Vec<RuleMatch>,
    unresolved: Vec<RuleMatch>,
}

pub fn assess(command: &str, settings: &RuntimeSettings) -> Assessment {
    let policy = settings.effective_command_policy();
    match analyze(command, &policy) {
        Ok(analysis) => decide(analysis),
        Err(reason) => Assessment::denial(reason),
    }
}

fn analyze(source: &str, policy: &CommandPolicy) -> Result<Analysis, String> {
    policy.validate().map_err(|e| e.to_string())?;
    if policy.exec_disabled {
        return Err("Command execution is disabled".into());
    }
    let mut analysis = Analysis::default();
    parse_source(source, policy, 0, &mut analysis)?;
    let mut seen = BTreeSet::new();
    analysis
        .commands
        .retain(|command| seen.insert(command.clone()));
    analysis.commands.truncate(MAX_REPORTED_COMMANDS);
    Ok(analysis)
}

fn decide(mut analysis: Analysis) -> Assessment {
    let uncertain = !analysis.unresolved.is_empty();
    if analysis.matches.is_empty() && !uncertain {
        return Assessment {
            decision: Decision::Allow,
            reason: None,
            risk: None,
            matched_rules: vec![],
            next_action: None,
            uncertain: false,
            commands: analysis.commands,
        };
    }
    let risk = if analysis.matches.iter().any(|rule| rule.source == "builtin") {
        "high"
    } else if analysis.matches.iter().any(|rule| rule.source == "user") {
        "protected"
    } else {
        "unknown"
    };

    let mut findings = analysis.matches;
    findings.append(&mut analysis.unresolved);
    let mut seen = BTreeSet::new();
    findings.retain(|rule| {
        seen.insert((
            rule.source,
            rule.command.clone(),
            rule.argument.clone(),
            rule.reason.clone(),
        ))
    });
    findings.sort_by_key(|rule| match rule.source {
        "builtin" => 0,
        "user" => 1,
        "legacy_whitelist" => 2,
        _ => 3,
    });
    let total = findings.len();
    let first = findings[0].reason.clone();
    let reason = if total > 1 {
        format!(
            "{first} (and {} more finding{})",
            total - 1,
            if total == 2 { "" } else { "s" }
        )
    } else {
        first
    };

    findings.truncate(16);
    Assessment {
        decision: Decision::RequireApproval,
        reason: Some(reason),
        risk: Some(risk),
        matched_rules: findings,
        next_action: Some("exec_approved"),
        uncertain,
        commands: analysis.commands,
    }
}

fn parse_source(
    source: &str,
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    if nesting > MAX_NESTING {
        return Err("Script nesting exceeds 8 levels".into());
    }
    if source.trim().is_empty() {
        return if nesting == 0 {
            Err("command must not be empty".into())
        } else {
            Ok(())
        };
    }
    if source.len() > MAX_SOURCE_BYTES
        || source
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(
            "command exceeds 16384 bytes or contains unsupported control characters".into(),
        );
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .map_err(|e| format!("Cannot initialize shell parser: {e}"))?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Cannot parse shell command".to_string())?;
    if tree.root_node().has_error() {
        return Err("Invalid or incomplete shell syntax".into());
    }
    walk(tree.root_node(), source, policy, nesting, analysis)
}

fn walk(
    root: Node<'_>,
    source: &str,
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    let mut pending = vec![(root, 0usize)];
    while let Some((node, depth)) = pending.pop() {
        if depth > MAX_SYNTAX_DEPTH {
            return Err("Shell syntax nesting exceeds 128 levels".into());
        }
        if node.kind() == "command" {
            inspect_command(node, source, policy, nesting, analysis)?;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        pending.extend(children.into_iter().map(|child| (child, depth + 1)));
    }
    Ok(())
}

fn require(condition: bool, reason: &'static str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(reason.into())
    }
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

fn has_dynamic(node: Node<'_>) -> bool {
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        if matches!(
            node.kind(),
            "expansion"
                | "simple_expansion"
                | "command_substitution"
                | "process_substitution"
                | "ansi_c_string"
                | "translated_string"
                | "brace_expression"
        ) {
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.named_children(&mut cursor));
    }
    false
}

fn inspect_command(
    node: Node<'_>,
    source: &str,
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    let Some(name) = node.child_by_field_name("name") else {
        uncertain(analysis, "<unknown>", "Cannot determine the command name");
        return Ok(());
    };
    let name_dynamic = has_dynamic(name);
    let mut words = shlex::split(text(name, source))
        .filter(|words| !words.is_empty())
        .unwrap_or_else(|| vec![text(name, source).to_string()]);
    if words.is_empty() {
        return Ok(());
    }
    let mut dynamic = vec![name_dynamic; words.len()];
    let mut cursor = node.walk();
    for argument in node.children_by_field_name("argument", &mut cursor) {
        let raw = text(argument, source);
        let value = shlex::split(raw)
            .filter(|words| words.len() == 1)
            .map(|mut words| words.remove(0))
            .unwrap_or_else(|| raw.to_string());
        words.push(value);
        dynamic.push(has_dynamic(argument));
    }
    inspect_words(&words, &dynamic, policy, nesting, analysis)
}

fn basename(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn resolve_home_command(word: &str) -> Option<String> {
    let tail = word
        .strip_prefix("$HOME/")
        .or_else(|| word.strip_prefix("${HOME}/"))?;
    if tail.is_empty() || tail.ends_with('/') {
        return None;
    }
    if !tail
        .chars()
        .all(|c| c.is_alphanumeric() || "/_.+-:@%,".contains(c))
    {
        return None;
    }
    let name = basename(tail);
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

pub(crate) fn trusted_executable(name: &str) -> bool {
    !name.contains('/')
        || ["/bin/", "/usr/bin/", "/sbin/", "/usr/sbin/"]
            .iter()
            .any(|prefix| {
                name.strip_prefix(prefix)
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
            })
}

fn matches_rule(rule: &str, first: &str, name: &str) -> bool {
    if rule.contains('/') {
        rule == first
    } else {
        rule == name
    }
}

fn inspect_words(
    words: &[String],
    dynamic: &[bool],
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    require(
        nesting <= MAX_NESTING,
        "Command wrapper nesting exceeds 8 levels",
    )?;
    let Some(first) = words.first() else {
        return Ok(());
    };
    let args = &words[1..];
    analysis.commands.push(first.clone());

    let dynamic_name = dynamic.first() == Some(&true);
    let resolved = if dynamic_name {
        resolve_home_command(first)
    } else {
        None
    };
    if (dynamic_name && resolved.is_none())
        || (!dynamic_name && first.chars().any(|c| "$`*?[]{}".contains(c)))
    {
        uncertain(
            analysis,
            first,
            "Dynamic command names cannot be statically verified",
        );
        return Ok(());
    }
    let dynamic_path = resolved.is_some();
    let name = resolved.as_deref().unwrap_or_else(|| basename(first));

    if dynamic_path {
        if let Some(rule) = policy.protected_commands.iter().find(|rule| {
            protected_rule_words(rule)
                .next()
                .is_some_and(|command| command.contains('/') && basename(command) == name)
        }) {
            uncertain(
                analysis,
                first,
                format!("Dynamic command path could match protected rule '{rule}'"),
            );
        }
    }

    let mut possible_rule = None;
    for rule in &policy.protected_commands {
        let mut pattern = protected_rule_words(rule);
        if !pattern
            .next()
            .is_some_and(|command| matches_rule(command, first, name))
        {
            continue;
        }
        let mut exact = true;
        for (index, expected) in pattern.enumerate() {
            if dynamic.get(index + 1) == Some(&true) {
                possible_rule.get_or_insert(rule);
                exact = false;
                break;
            }
            if args.get(index).is_none_or(|actual| actual != expected) {
                exact = false;
                break;
            }
        }
        if exact {
            possible_rule = None;
            analysis.matches.push(RuleMatch {
                source: "user",
                command: name.to_string(),
                reason: format!("'{rule}' is protected by a user rule"),
                argument: None,
                rule_id: None,
            });
            break;
        }
    }
    if let Some(rule) = possible_rule {
        uncertain(
            analysis,
            name,
            format!("Dynamic arguments could match protected rule '{rule}'"),
        );
    }

    for rule in BUILTIN_RULES {
        if rule.command != name || policy.disabled_builtin_rules.iter().any(|id| id == rule.id) {
            continue;
        }
        let matched = args.iter().enumerate().find(|(index, arg)| {
            dynamic.get(index + 1) != Some(&true) && rule.arguments.contains(&arg.as_str())
        });
        if rule.arguments.is_empty() || matched.is_some() {
            analysis.matches.push(RuleMatch {
                source: "builtin",
                command: name.to_string(),
                reason: rule.reason.into(),
                argument: matched.map(|(_, arg)| arg.clone()),
                rule_id: Some(rule.id.to_string()),
            });
        } else if dynamic.iter().skip(1).any(|argument| *argument) {
            uncertain(
                analysis,
                name,
                format!("Dynamic arguments could match a built-in rule for '{name}'"),
            );
        }
    }
    if name.starts_with("mkfs.")
        && !policy
            .disabled_builtin_rules
            .iter()
            .any(|id| id == MKFS_RULE_ID)
    {
        analysis.matches.push(RuleMatch {
            source: "builtin",
            command: name.to_string(),
            reason: "Formats a filesystem; existing data is destroyed".into(),
            argument: None,
            rule_id: Some(MKFS_RULE_ID.to_string()),
        });
    }

    if let Some(list) = &policy.legacy_whitelist {
        if !list.iter().any(|rule| matches_rule(rule, first, name)) {
            analysis.matches.push(RuleMatch {
                source: "legacy_whitelist",
                command: name.to_string(),
                reason: format!(
                    "'{name}' is outside the preserved legacy allowlist and requires approval"
                ),
                argument: None,
                rule_id: None,
            });
        } else if let Some(reason) = legacy_argument_violation(name, words) {
            analysis.matches.push(RuleMatch {
                source: "legacy_whitelist",
                command: name.to_string(),
                reason,
                argument: None,
                rule_id: None,
            });
        }
    }

    let shell = ["sh", "bash", "dash", "zsh", "ksh", "ash", "fish"].contains(&name);

    if shell {
        inspect_shell(
            name,
            args,
            dynamic.get(1..).unwrap_or_default(),
            policy,
            nesting,
            analysis,
        )?;
    } else if name == "eval" {
        let code = args.join(" ");
        if code.contains(['$', '`', '\\']) {
            uncertain(
                analysis,
                name,
                "eval receives a dynamic string that cannot be statically verified",
            );
        } else {
            parse_source(&code, policy, nesting + 1, analysis)?;
        }
    } else if matches!(name, "su" | "runuser") {
        if let Some(index) = args
            .iter()
            .position(|arg| matches!(arg.as_str(), "-c" | "--command"))
        {
            let Some(code) = args.get(index + 1) else {
                uncertain(
                    analysis,
                    name,
                    format!("{name} -c has no command that can be statically verified"),
                );
                return Ok(());
            };
            if dynamic.get(index + 2) == Some(&true) {
                uncertain(
                    analysis,
                    name,
                    format!("{name} -c receives dynamic command text"),
                );
            } else {
                parse_source(code, policy, nesting + 1, analysis)?;
            }
        } else if name == "runuser" {
            match wrapper_inner(name, args) {
                Some(inner) if !inner.is_empty() => inspect_wrapped(
                    inner.as_ref(),
                    wrapped_dynamic(inner.as_ref(), matches!(inner, Cow::Borrowed(_)), dynamic),
                    policy,
                    nesting,
                    analysis,
                )?,
                _ => uncertain(analysis, name, "runuser without a command starts a shell"),
            }
        } else {
            uncertain(
                analysis,
                name,
                "su starts a login shell that cannot be statically verified",
            );
        }
    }

    if is_wrapper(name) {
        if name == "sudo"
            && (args.iter().any(|arg| {
                arg == "--shell"
                    || arg == "--login"
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && (arg.contains('s') || arg.contains('i')))
            }))
        {
            uncertain(
                analysis,
                name,
                "sudo shell mode starts an interactive shell and cannot be statically verified",
            );
        } else {
            let inner = wrapper_inner(name, args);
            match inner {
                Some(inner) if !inner.is_empty() => {
                    inspect_wrapped(
                        inner.as_ref(),
                        wrapped_dynamic(inner.as_ref(), matches!(inner, Cow::Borrowed(_)), dynamic),
                        policy,
                        nesting,
                        analysis,
                    )?;
                }
                Some(_) => {}
                None if matches!(name, "sudo" | "doas") => uncertain(
                    analysis,
                    name,
                    "Privilege wrapper without a command starts an interactive shell",
                ),
                None => {}
            }
        }
    }
    Ok(())
}

fn inspect_shell(
    name: &str,
    args: &[String],
    dynamic: &[bool],
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    if version_only(args) {
        return Ok(());
    }
    let mut words = args.iter().enumerate();
    let mut stdin = false;
    while let Some((index, arg)) = words.next() {
        if dynamic.get(index) == Some(&true) {
            break;
        }
        match arg.as_str() {
            "--" => {
                if !stdin && words.next().is_some() {
                    return Ok(());
                }
                break;
            }
            "-" => break,
            "-o" | "-O" | "+o" | "+O" | "--rcfile" | "--init-file" => {
                words.next();
            }
            arg if arg == "--command"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c')) =>
            {
                if let Some((index, code)) = words.next() {
                    if dynamic.get(index) != Some(&true) {
                        return parse_source(code, policy, nesting + 1, analysis);
                    }
                }
                break;
            }
            arg if !arg.starts_with(['-', '+']) => {
                if !stdin {
                    return Ok(());
                }
                break;
            }
            arg => {
                stdin |= arg == "--stdin"
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('s'));
            }
        }
    }
    uncertain(
        analysis,
        name,
        "Cannot determine the commands supplied to the shell",
    );
    Ok(())
}

fn version_only(args: &[String]) -> bool {
    !args.is_empty()
        && args
            .iter()
            .all(|arg| matches!(arg.as_str(), "--version" | "-V" | "-v" | "--help" | "-h"))
}

fn uncertain(analysis: &mut Analysis, command: &str, reason: impl Into<String>) {
    analysis.unresolved.push(RuleMatch {
        source: "analysis",
        command: command.to_string(),
        reason: reason.into(),
        argument: None,
        rule_id: None,
    });
}

fn is_wrapper(name: &str) -> bool {
    [
        "sudo", "doas", "pkexec", "env", "command", "builtin", "nohup", "timeout", "nice",
        "stdbuf", "exec", "xargs", "busybox",
    ]
    .contains(&name)
}

fn wrapped_dynamic<'a>(inner: &[String], borrowed: bool, dynamic: &'a [bool]) -> &'a [bool] {
    if borrowed && dynamic.len() >= inner.len() {
        &dynamic[dynamic.len() - inner.len()..]
    } else {
        &[]
    }
}

fn inspect_wrapped(
    inner: &[String],
    dynamic: &[bool],
    policy: &CommandPolicy,
    nesting: usize,
    analysis: &mut Analysis,
) -> Result<(), String> {
    inspect_words(inner, dynamic, policy, nesting + 1, analysis)
}

fn wrapper_inner<'a>(name: &str, args: &'a [String]) -> Option<Cow<'a, [String]>> {
    if name == "env" {
        for (index, arg) in args.iter().enumerate() {
            if let Some(code) = arg
                .strip_prefix("--split-string=")
                .or_else(|| arg.strip_prefix("-S").filter(|code| !code.is_empty()))
            {
                return Some(Cow::Owned(
                    shlex::split(code).unwrap_or_else(|| vec![code.to_string()]),
                ));
            }
            if matches!(arg.as_str(), "-S" | "--split-string") {
                return args.get(index + 1).map(|code| {
                    Cow::Owned(shlex::split(code).unwrap_or_else(|| vec![code.clone()]))
                });
            }
        }
    }
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            index += 1;
            break;
        }
        if arg.starts_with('-') {
            let takes_value = match name {
                "sudo" => [
                    "-u", "-g", "-h", "-p", "-C", "-T", "-R", "-D", "--user", "--group", "--host",
                    "--prompt", "--chdir",
                ]
                .contains(&arg.as_str()),
                "doas" => ["-u", "-C"].contains(&arg.as_str()),
                "pkexec" => ["--user", "--argv0"].contains(&arg.as_str()),
                "runuser" => ["-u", "-g", "--user", "--group"].contains(&arg.as_str()),
                "env" => ["-u", "-C", "-S", "--unset", "--chdir", "--split-string"]
                    .contains(&arg.as_str()),
                "xargs" => [
                    "-n",
                    "-P",
                    "-I",
                    "-L",
                    "-a",
                    "-E",
                    "-d",
                    "-s",
                    "--max-args",
                    "--max-procs",
                    "--replace",
                    "--max-lines",
                    "--arg-file",
                    "--delimiter",
                ]
                .contains(&arg.as_str()),
                "nice" => ["-n", "--adjustment"].contains(&arg.as_str()),
                "stdbuf" => {
                    ["-i", "-o", "-e", "--input", "--output", "--error"].contains(&arg.as_str())
                }
                "timeout" => ["-k", "-s", "--kill-after", "--signal"].contains(&arg.as_str()),
                "exec" => arg == "-a",
                _ => false,
            };
            index += if takes_value { 2 } else { 1 };
        } else if name == "env" && arg.contains('=') {
            index += 1;
        } else {
            break;
        }
    }
    if name == "timeout" {
        index += 1;
    }
    (index < args.len()).then(|| Cow::Borrowed(&args[index..]))
}

fn legacy_argument_violation(name: &str, words: &[String]) -> Option<String> {
    if !LEGACY_DIAGNOSTIC_COMMANDS.contains(&name) || !trusted_executable(&words[0]) {
        return None;
    }
    let args = &words[1..];
    match name {
        "date" => {
            let allowed = args.iter().all(|arg| {
                matches!(
                    arg.as_str(),
                    "-u" | "--utc"
                        | "--universal"
                        | "-I"
                        | "-Id"
                        | "-Ih"
                        | "-Im"
                        | "-Is"
                        | "-Ins"
                        | "--iso-8601"
                        | "--iso-8601=date"
                        | "--iso-8601=hours"
                        | "--iso-8601=minutes"
                        | "--iso-8601=seconds"
                        | "--iso-8601=ns"
                        | "-R"
                        | "--rfc-email"
                ) || arg.starts_with('+')
            });
            (!allowed).then(|| "date may only query or format time".into())
        }
        "hostname" if !args.is_empty() => Some("hostname may only query the hostname".into()),
        "ss" if args.iter().any(|arg| {
            arg.starts_with("--kill")
                || (arg.len() > 2 && "--kill".starts_with(arg.as_str()))
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('K'))
        }) =>
        {
            Some("Terminating network connections is blocked".into())
        }
        "file"
            if args.iter().any(|arg| {
                arg.starts_with("--compile")
                    || (arg.len() > 2 && "--compile".starts_with(arg.as_str()))
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('C'))
            }) =>
        {
            Some("Compiling a magic database is blocked".into())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(policy: CommandPolicy) -> RuntimeSettings {
        RuntimeSettings {
            command_policy: Some(policy),
            ..Default::default()
        }
    }

    fn classify(command: &str, policy: CommandPolicy) -> Assessment {
        assess(command, &settings(policy))
    }

    #[test]
    fn ordinary_commands_need_no_allowlist_or_approval() {
        for command in [
            "ls -la /var/log",
            "echo ok | grep ok",
            "cat /etc/os-release",
            "docker compose ps",
            "git status && git diff",
            "printf 'x' > /tmp/x",
            "bash -c 'ls -la'",
        ] {
            let result = classify(command, CommandPolicy::default());
            assert_eq!(result.decision, Decision::Allow, "{command}: {result:?}");
        }
    }

    #[test]
    fn builtin_rules_require_approval_and_cannot_be_overridden() {
        for command in [
            "rm -rf /tmp/x",
            "sudo rm -rf /",
            "/bin/rm -f file",
            "find . -name x -delete",
            "find . -exec rm {} ;",
            "systemctl reboot",
            "dd if=/dev/zero of=/dev/sda",
            "mkfs.ext4 /dev/sdb1",
            "echo $(rm -rf /tmp/x)",
            "bash -c 'rm -rf /tmp/x'",
            "su -c 'rm -rf /tmp/x'",
            "runuser -u root -- rm -rf /tmp/x",
            "pkexec --user root rm -rf /tmp/x",
            "chroot /mnt rm -rf /tmp/x",
        ] {
            let result = classify(
                command,
                CommandPolicy {
                    protected_commands: vec!["ls".into()],
                    ..Default::default()
                },
            );
            assert_eq!(
                result.decision,
                Decision::RequireApproval,
                "{command}: {result:?}"
            );
            assert!(
                result
                    .matched_rules
                    .iter()
                    .any(|rule| rule.source == "builtin"),
                "{command}: {result:?}"
            );
            assert_eq!(result.next_action, Some("exec_approved"));
        }
    }

    #[test]
    fn disabled_builtin_rules_stop_matching_while_user_rules_still_apply() {
        let policy = CommandPolicy {
            disabled_builtin_rules: vec!["rm".into(), MKFS_RULE_ID.into()],
            ..Default::default()
        };
        let removed = classify("rm -rf /tmp/x", policy.clone());
        assert_eq!(removed.decision, Decision::Allow, "{removed:?}");
        assert!(removed.matched_rules.is_empty());
        let filesystem = classify("mkfs.ext4 /dev/sdb1", policy.clone());
        assert_eq!(filesystem.decision, Decision::Allow, "{filesystem:?}");
        assert!(filesystem.matched_rules.is_empty());
        let still_active = classify("dd if=/dev/zero of=/dev/sda", policy.clone());
        assert_eq!(still_active.decision, Decision::RequireApproval);
        assert!(still_active
            .matched_rules
            .iter()
            .any(|rule| rule.source == "builtin"));
        let custom = CommandPolicy {
            protected_commands: vec!["rm".into()],
            ..policy
        };
        let covered = classify("rm -rf /tmp/x", custom);
        assert_eq!(covered.decision, Decision::RequireApproval);
        assert!(covered
            .matched_rules
            .iter()
            .any(|rule| rule.source == "user"));
        let rule = classify("rm -rf /tmp/x", CommandPolicy::default());
        assert_eq!(rule.matched_rules[0].rule_id.as_deref(), Some("rm"));
    }

    #[test]
    fn user_rules_add_protection_without_disabling_builtins() {
        let result = classify(
            "curl https://example.com",
            CommandPolicy {
                protected_commands: vec!["curl".into()],
                ..Default::default()
            },
        );
        assert_eq!(result.decision, Decision::RequireApproval);
        assert!(result
            .matched_rules
            .iter()
            .any(|rule| rule.source == "user"));
        let builtin = classify(
            "rm -rf /tmp/x",
            CommandPolicy {
                protected_commands: vec!["curl".into()],
                ..Default::default()
            },
        );
        assert!(builtin
            .matched_rules
            .iter()
            .any(|rule| rule.source == "builtin"));
    }

    #[test]
    fn custom_rules_match_command_and_leading_argument_tokens() {
        let policy = CommandPolicy {
            protected_commands: vec!["docker rmi".into(), "/usr/bin/docker image rm".into()],
            ..Default::default()
        };
        for (command, rule) in [
            ("docker rmi image", "docker rmi"),
            ("sudo -u root /usr/bin/docker 'rmi' image", "docker rmi"),
            ("docker ps && docker rmi image", "docker rmi"),
            ("bash -c 'docker rmi image'", "docker rmi"),
            ("/usr/bin/docker image rm image", "/usr/bin/docker image rm"),
        ] {
            let result = classify(command, policy.clone());
            assert_eq!(result.decision, Decision::RequireApproval, "{command}");
            assert!(!result.uncertain, "{command}");
            assert!(result
                .matched_rules
                .iter()
                .any(|entry| { entry.source == "user" && entry.reason.contains(rule) }));
        }
        for command in [
            "docker ps",
            "docker rmi-preview",
            "docker run example rmi",
            "docker",
            "docker image rm image",
            "docker --context prod rmi image",
            "docker ps \"$FILTER\"",
            "printf 'docker rmi'",
        ] {
            assert_eq!(
                classify(command, policy.clone()).decision,
                Decision::Allow,
                "{command}",
            );
        }
        for command in ["docker \"$ACTION\" image", "sudo docker \"$ACTION\" image"] {
            let result = classify(command, policy.clone());
            assert_eq!(result.decision, Decision::RequireApproval, "{command}");
            assert!(result.uncertain, "{command}");
        }
    }

    #[test]
    fn ordinary_opaque_scripts_are_allowed_without_an_approval_finding() {
        for command in [
            "python3 -u script.py",
            "python3 -c 'print(1)'",
            "node -e 'console.log(1)'",
            "ruby script.rb",
            "sed -n '1p' input.txt",
            "./deploy.sh",
            "/opt/tools/report",
            "source ./profile.sh",
            "bash script.sh -c",
            "sudo python3 -u script.py",
            "python3 --version",
        ] {
            let result = classify(command, CommandPolicy::default());
            assert_eq!(result.decision, Decision::Allow, "{command}: {result:?}");
            assert!(!result.uncertain, "{command}");
            assert!(result.matched_rules.is_empty(), "{command}");
        }
    }

    #[test]
    fn explicit_rules_win_for_scripts_and_nested_commands() {
        let policy = CommandPolicy {
            protected_commands: vec!["python3 -c".into(), "/opt/tools/report".into()],
            ..Default::default()
        };
        for command in [
            "python3 -c 'print(1)'",
            "/opt/tools/report",
            "bash -o pipefail -c 'python3 -c \"print(1)\"'",
            "sudo -u root /opt/tools/report",
            "eval 'python3 -c \"print(1)\"'",
        ] {
            let result = classify(command, policy.clone());
            assert_eq!(result.decision, Decision::RequireApproval, "{command}");
            assert_eq!(result.risk, Some("protected"), "{command}");
            assert_eq!(result.next_action, Some("exec_approved"));
            assert!(!result.uncertain, "{command}");
        }
        assert_eq!(
            classify("python3 -u script.py", policy).decision,
            Decision::Allow
        );

        let result = classify("python3 script.py && rm tmp.txt", CommandPolicy::default());
        assert_eq!(result.decision, Decision::RequireApproval);
        assert_eq!(result.risk, Some("high"));
        assert_eq!(result.matched_rules[0].source, "builtin");
        assert!(!result.uncertain);
    }

    #[test]
    fn dynamic_commands_and_potential_rule_matches_still_require_approval() {
        let policy = CommandPolicy {
            protected_commands: vec!["docker rmi".into()],
            ..Default::default()
        };
        for command in [
            "$CMD",
            "sh -c \"$CMD\"",
            "bash -c \"echo $ARGS\"",
            "bash -s arg",
            "sudo \"$CMD\"",
            "sudo -u root",
            "su -",
            "runuser -u root",
            "docker \"$ACTION\" image",
            "systemctl \"$ACTION\"",
        ] {
            let result = classify(command, policy.clone());
            assert_eq!(
                result.decision,
                Decision::RequireApproval,
                "{command}: {result:?}"
            );
            assert!(result.uncertain, "{command}: {result:?}");
            assert_eq!(result.risk, Some("unknown"), "{command}");
        }
    }

    #[test]
    fn invalid_input_and_disabled_execution_are_denied() {
        assert_eq!(
            classify("ls 'unterminated", CommandPolicy::default()).decision,
            Decision::Deny
        );
        assert_eq!(
            classify("", CommandPolicy::default()).decision,
            Decision::Deny
        );
        let disabled = CommandPolicy {
            exec_disabled: true,
            ..Default::default()
        };
        assert_eq!(classify("ls", disabled).decision, Decision::Deny);
    }

    #[test]
    fn migrated_whitelist_still_requires_approval_for_other_commands() {
        let policy = CommandPolicy {
            legacy_whitelist: Some(vec!["ls".into(), "date".into()]),
            ..Default::default()
        };
        assert_eq!(classify("ls -la", policy.clone()).decision, Decision::Allow);
        let other = classify("cat /etc/passwd", policy.clone());
        assert_eq!(other.decision, Decision::RequireApproval);
        assert!(other
            .matched_rules
            .iter()
            .any(|rule| rule.source == "legacy_whitelist"));
        let dangerous_date = classify("date -s 12:00", policy);
        assert_eq!(dangerous_date.decision, Decision::RequireApproval);
        assert!(dangerous_date
            .matched_rules
            .iter()
            .any(|rule| rule.source == "legacy_whitelist"));
    }

    #[test]
    fn nested_wrappers_are_analyzed() {
        let result = classify(
            "sudo -u root env A=1 timeout 5 rm -f /tmp/x",
            CommandPolicy::default(),
        );
        assert_eq!(result.decision, Decision::RequireApproval);
        assert!(result.commands.iter().any(|command| command == "rm"));
    }

    #[test]
    fn home_relative_paths_resolve_to_command_names_for_rule_matching() {
        for command in [
            "$HOME/.local/bin/uv pip install requests",
            "${HOME}/bin/python train.py",
            "~/bin/python train.py",
            "\"${HOME}/bin/python\" train.py",
            "nohup $HOME/bin/python train.py",
            "env A=1 $HOME/bin/python train.py",
            "sudo $HOME/bin/python train.py",
            "bash -c '$HOME/bin/python train.py'",
        ] {
            let result = classify(command, CommandPolicy::default());
            assert_eq!(result.decision, Decision::Allow, "{command}: {result:?}");
            assert!(!result.uncertain, "{command}: {result:?}");
        }
    }

    #[test]
    fn resolved_home_paths_still_match_rules_and_keep_dynamic_names_uncertain() {
        for command in [
            "$HOME/bin/rm file",
            "${HOME}/bin/rm -rf /tmp/x",
            "\"$HOME/bin/rm\" file",
            "nohup $HOME/bin/rm -f /tmp/x",
            "env A=1 $HOME/bin/rm -f /tmp/x",
            "sudo $HOME/bin/rm -f /tmp/x",
            "bash -c '$HOME/bin/rm -f /tmp/x'",
        ] {
            let result = classify(command, CommandPolicy::default());
            assert_eq!(
                result.decision,
                Decision::RequireApproval,
                "{command}: {result:?}"
            );
            assert!(
                result
                    .matched_rules
                    .iter()
                    .any(|rule| rule.source == "builtin" && rule.command == "rm"),
                "{command}: {result:?}"
            );
            assert!(!result.uncertain, "{command}: {result:?}");
        }
        for command in [
            "$COMMAND",
            "$HOME/bin/$COMMAND",
            "${HOME}/bin/$COMMAND",
            "$HOME/bin/rm$SUFFIX",
            "./bin/py*",
            "$HOME/bin/py*",
            "$(printf rm) file",
            "\"$HOME/bin/$COMMAND\"",
        ] {
            let result = classify(command, CommandPolicy::default());
            assert_eq!(
                result.decision,
                Decision::RequireApproval,
                "{command}: {result:?}"
            );
            assert!(result.uncertain, "{command}: {result:?}");
        }
    }

    #[test]
    fn dynamic_home_paths_cannot_bypass_user_rules() {
        let by_name = CommandPolicy {
            protected_commands: vec!["python".into()],
            ..Default::default()
        };
        let result = classify("$HOME/bin/python train.py", by_name);
        assert_eq!(result.decision, Decision::RequireApproval);
        assert!(result
            .matched_rules
            .iter()
            .any(|rule| rule.source == "user"));
        assert!(!result.uncertain);

        let by_path = CommandPolicy {
            protected_commands: vec!["/opt/tools/report".into()],
            ..Default::default()
        };
        let possible = classify("$HOME/bin/report", by_path.clone());
        assert_eq!(possible.decision, Decision::RequireApproval);
        assert!(possible.uncertain);

        let unrelated = classify("$HOME/.local/bin/uv pip list", by_path);
        assert_eq!(unrelated.decision, Decision::Allow, "{unrelated:?}");
    }
}
