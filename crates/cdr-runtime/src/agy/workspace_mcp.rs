//! Per-project native HTTP MCP configuration. The ACP client owns OAuth.
use super::{AgyError, Result, config::Project};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, net::IpAddr};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMcp {
    pub url: String,
    pub projects: BTreeSet<String>,
}

impl WorkspaceMcp {
    pub fn validate(&self, projects: &[Project]) -> Result<()> {
        let bad_url = || {
            AgyError::Invalid(
                "Workspace MCP requires an HTTPS /mcp URL (HTTP is allowed on loopback).".into(),
            )
        };
        let url = Url::parse(&self.url).map_err(|_| bad_url())?;
        let host = url.host_str().ok_or_else(bad_url)?;
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.path().ends_with("/mcp")
        {
            return Err(bad_url());
        }
        if self.projects.is_empty()
            || self
                .projects
                .iter()
                .any(|name| !projects.iter().any(|p| p.name == *name))
        {
            return Err(AgyError::Invalid(
                "Workspace MCP must name explicitly configured AGY projects.".into(),
            ));
        }
        Ok(())
    }

    pub fn server(&self, key: &str) -> Value {
        json!({"name":"vps-workspace", "type":"http", "url":self.url,
            "headers":[{"name":"X-MCP-Conversation-Key", "value":key}]})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_the_endpoint_and_the_enabled_projects() {
        let project = Project {
            name: "demo".into(),
            cwd: "/unused".into(),
            channel_id: None,
        };
        let mut cfg = WorkspaceMcp {
            url: "https://example.org/mcp".into(),
            projects: BTreeSet::from(["demo".into()]),
        };
        assert!(cfg.validate(std::slice::from_ref(&project)).is_ok());
        assert!(cfg.validate(&[]).is_err());
        for value in [
            "http://example.org/mcp",
            "https://owner:pass@example.org/mcp",
            "https://example.org/mcp?q=1",
            "https://example.org/bridge",
        ] {
            cfg.url = value.into();
            assert!(cfg.validate(std::slice::from_ref(&project)).is_err());
        }
        cfg.url = "http://[::1]:8080/mcp".into();
        assert!(cfg.validate(&[project]).is_ok());
        assert_ne!(cfg.server("first"), cfg.server("second"));
    }
}
