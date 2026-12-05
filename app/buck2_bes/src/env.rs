/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! `$VAR` and `${VAR}` expansion in the helper's BES settings.

pub fn expand_bes_config_env_vars(raw: &str) -> String {
    expand_bes_config_env_vars_with(raw, |name| std::env::var(name).ok())
}

/// `[bes] header` entries as name and value, and the variables they named that were unset or
/// empty, which turn the BES sink off.
pub type BesHeadersAndMissingVars = (Vec<(String, String)>, Vec<String>);

pub fn expand_bes_config_env_vars_with<F>(raw: &str, env: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    expand_bes_config_env_vars_reporting(raw, env).0
}

/// `expand_bes_config_env_vars_with`, which also names the variables that were unset or empty
/// and so expanded to nothing.
pub fn expand_bes_config_env_vars_reporting<F>(raw: &str, mut env: F) -> (String, Vec<String>)
where
    F: FnMut(&str) -> Option<String>,
{
    let mut missing = Vec::new();
    let mut lookup = |name: &str| match env(name).filter(|value| !value.is_empty()) {
        Some(value) => value,
        None => {
            missing.push(name.to_owned());
            String::new()
        }
    };
    let mut expanded = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '$' {
            expanded.push(ch);
            continue;
        }

        match chars.peek().copied() {
            Some('{') => {
                chars.next();
                let mut name = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    name.push(c);
                }

                if closed && is_env_name(&name) {
                    expanded.push_str(&lookup(&name));
                } else {
                    expanded.push('$');
                    expanded.push('{');
                    expanded.push_str(&name);
                    if closed {
                        expanded.push('}');
                    }
                }
            }
            Some(c) if is_env_name_start(c) => {
                let mut name = String::new();
                while let Some(c) = chars.peek().copied() {
                    if !is_env_name_char(c) {
                        break;
                    }
                    name.push(c);
                    chars.next();
                }
                expanded.push_str(&lookup(&name));
            }
            _ => expanded.push('$'),
        }
    }

    (expanded, missing)
}

/// The warning for a `bes.header` entry that names an unset variable, which turns BES off
/// rather than send the header empty: a server takes an empty API key for no key at all. It
/// names the variables and the key, never a value.
pub fn missing_bes_header_env_warning(missing: &[String], whose: &str) -> String {
    let names = missing
        .iter()
        .map(|name| format!("${name}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "BES disabled: `bes.header`, or the `[buck2_re_client] http_headers` it falls back to, names {names}, which is not set in {whose} environment, so its value would be sent empty"
    )
}

/// The headers the BES sink sends: the `[bes] header` entries, already expanded, or, when
/// there are none and `[bes] connection = re_client` is set, the remote execution client's
/// `[buck2_re_client] http_headers`. The variables that expanded to nothing are returned with
/// them, so the caller turns BES off as it does for a `[bes] header` entry.
pub fn resolve_bes_headers<F>(
    header_entries: BesHeadersAndMissingVars,
    connection_headers: Option<&[(String, String)]>,
    mut env: F,
) -> BesHeadersAndMissingVars
where
    F: FnMut(&str) -> Option<String>,
{
    let (headers, mut missing) = header_entries;
    if !headers.is_empty() {
        return (headers, missing);
    }
    // The remote execution client expands `$VAR` in these itself when it sends them, so the
    // config holds references, not values: sent as written, a server refuses the credential.
    let borrowed = connection_headers
        .unwrap_or_default()
        .iter()
        .map(|(key, value)| {
            let (key, unset_in_key) = expand_bes_config_env_vars_reporting(key, &mut env);
            let (value, unset_in_value) = expand_bes_config_env_vars_reporting(value, &mut env);
            missing.extend(unset_in_key);
            missing.extend(unset_in_value);
            (key, value)
        })
        .collect();
    (borrowed, missing)
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_env_name_start) && chars.all(is_env_name_char)
}

fn is_env_name_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_env_name_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}
