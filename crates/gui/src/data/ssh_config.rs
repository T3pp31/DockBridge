use std::collections::HashSet;

use super::profiles::{AuthKind, ConnectionProfileData};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfigHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<String>,
}

fn strip_ssh_config_comment(line: &str) -> &str {
    let mut escaped = false;
    let mut quoted = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

fn ssh_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for character in strip_ssh_config_comment(line).chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            '=' if !quoted && current.is_empty() => {}
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn expand_identity_file(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).display().to_string();
        }
    }
    path.to_string()
}

/// Parses the OpenSSH `Host` subset DockBridge imports. Exact aliases are
/// importable; wildcard/negated blocks are retained as matching defaults.
pub fn parse_ssh_config(contents: &str) -> Vec<SshConfigHost> {
    #[derive(Default)]
    struct Block {
        patterns: Vec<String>,
        directives: Vec<(String, Vec<String>)>,
        global: bool,
    }

    let mut blocks = vec![Block {
        global: true,
        ..Block::default()
    }];
    let mut aliases: Vec<String> = Vec::new();
    let mut seen_aliases = HashSet::new();

    for raw in contents.lines() {
        let tokens = ssh_tokens(raw);
        if tokens.is_empty() {
            continue;
        }
        let keyword = tokens[0].to_ascii_lowercase();
        if keyword == "host" {
            let patterns = tokens[1..].to_vec();
            blocks.push(Block {
                patterns: patterns.clone(),
                directives: Vec::new(),
                global: false,
            });
            for pattern in &patterns {
                if !pattern.contains('*') && !pattern.contains('?') && !pattern.starts_with('!') {
                    let normalized = pattern.to_ascii_lowercase();
                    if seen_aliases.insert(normalized) {
                        aliases.push(pattern.clone());
                    }
                }
            }
        } else if keyword == "match" {
            blocks.push(Block::default());
        } else {
            let index = blocks.len().saturating_sub(1);
            blocks[index]
                .directives
                .push((keyword, tokens[1..].to_vec()));
        }
    }

    aliases
        .into_iter()
        .filter_map(|alias| {
            let alias_lower = alias.to_ascii_lowercase();
            let mut result = SshConfigHost {
                alias: alias.clone(),
                hostname: None,
                user: None,
                port: None,
                identity_files: Vec::new(),
            };
            for block in &blocks {
                if !block.global {
                    let mut positive = false;
                    for pattern in &block.patterns {
                        if let Some(negated) = pattern.strip_prefix('!') {
                            if wildcard_match(negated, &alias_lower) {
                                positive = false;
                                break;
                            }
                        } else if wildcard_match(&pattern.to_ascii_lowercase(), &alias_lower) {
                            positive = true;
                        }
                    }
                    if !positive {
                        continue;
                    }
                }
                for (key, arguments) in &block.directives {
                    match (key.as_str(), arguments.first()) {
                        ("hostname", Some(value)) if result.hostname.is_none() => {
                            if !value.contains('%') && !value.contains('\0') {
                                result.hostname = Some(value.clone());
                            }
                        }
                        ("user", Some(value)) if result.user.is_none() => {
                            if !value.contains('%') && !value.contains('\0') {
                                result.user = Some(value.clone());
                            }
                        }
                        ("port", Some(value)) if result.port.is_none() => {
                            if let Ok(port) = value.parse::<u16>() {
                                if port != 0 {
                                    result.port = Some(port);
                                }
                            }
                        }
                        ("identityfile", Some(value)) => {
                            result.identity_files.push(expand_identity_file(value));
                        }
                        _ => {}
                    }
                }
            }
            if result.hostname.is_some()
                || result.user.is_some()
                || result.port.is_some()
                || !result.identity_files.is_empty()
            {
                Some(result)
            } else {
                None
            }
        })
        .collect()
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern == value;
    }
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let mut p = 0;
    let mut v = 0;
    let mut star = None;
    let mut star_value = 0;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            star_value = v;
            p += 1;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            star_value += 1;
            v = star_value;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

pub fn profiles_from_ssh_config(hosts: &[SshConfigHost]) -> Vec<ConnectionProfileData> {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string());
    hosts
        .iter()
        .map(|host| {
            let mut profile = ConnectionProfileData::new(
                host.alias.clone(),
                host.hostname.clone().unwrap_or_else(|| host.alias.clone()),
                host.user.clone().unwrap_or_else(|| user.clone()),
            );
            profile.port = host.port.unwrap_or(22);
            if let Some(key) = host.identity_files.first() {
                profile.auth_kind = AuthKind::PrivateKey;
                profile.private_key_path = Some(key.clone());
            }
            profile
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_config_exact_host_import() {
        let parsed = parse_ssh_config("Host example\n  HostName example.com\n  User deploy\n  Port 2222\n  IdentityFile ~/.ssh/id_ed25519\n");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].hostname.as_deref(), Some("example.com"));
        assert_eq!(parsed[0].user.as_deref(), Some("deploy"));
        assert_eq!(parsed[0].port, Some(2222));
        assert_eq!(parsed[0].identity_files.len(), 1);
    }

    #[test]
    fn ssh_config_wildcard_defaults_apply() {
        let parsed = parse_ssh_config("Host *\n  User default\nHost web\n  HostName web.example\n");
        assert_eq!(parsed[0].user.as_deref(), Some("default"));
        assert_eq!(parsed[0].hostname.as_deref(), Some("web.example"));
    }
}
