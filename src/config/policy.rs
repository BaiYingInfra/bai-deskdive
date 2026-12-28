use crate::{control::policy::ActionClass, models::ModelError};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BoundariesConfig {
    #[serde(deserialize_with = "app_ids")]
    pub private_apps: Vec<String>,
    #[serde(deserialize_with = "app_ids")]
    pub blocked_apps: Vec<String>,
    pub blocked_regions: Vec<BlockedRegion>,
    #[serde(deserialize_with = "app_ids")]
    pub only_apps: Vec<String>,
    pub open_url_hosts: Vec<String>,
    pub blocked_actions: Vec<ActionClass>,
    pub protect_password_managers: bool,
}

impl Default for BoundariesConfig {
    fn default() -> Self {
        Self {
            private_apps: Vec::new(),
            blocked_apps: Vec::new(),
            blocked_regions: Vec::new(),
            only_apps: Vec::new(),
            open_url_hosts: Vec::new(),
            blocked_actions: Vec::new(),
            protect_password_managers: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockedRegion {
    pub display: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub(crate) fn prohibited_identity_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

impl BoundariesConfig {
    pub(super) fn validate(&self) -> Result<(), ModelError> {
        for id in self
            .only_apps
            .iter()
            .chain(&self.blocked_apps)
            .chain(&self.private_apps)
        {
            validate_app_id(id)?;
        }
        if self
            .blocked_actions
            .iter()
            .any(|action| !action.is_public_rule())
        {
            return Err(super::invalid("Invalid policy action"));
        }
        for region in &self.blocked_regions {
            region.validate()?;
        }
        Ok(())
    }
}

pub(super) fn validate_app_id(id: &str) -> Result<(), ModelError> {
    if id.is_empty()
        || id.trim() != id
        || id.contains(['*', '?'])
        || id.starts_with('^')
        || id.ends_with('$')
        || id.contains(prohibited_identity_char)
        || super::looks_secret(id)
    {
        return Err(super::invalid("Expected an exact application identifier"));
    }
    Ok(())
}

impl BlockedRegion {
    pub(super) fn validate(&self) -> Result<(), ModelError> {
        if self.display.trim().is_empty()
            || self.display.trim() != self.display
            || self.display.contains(prohibited_identity_char)
            || super::looks_secret(&self.display)
            || self.width == 0
            || self.height == 0
            || self.x.checked_add(self.width).is_none()
            || self.y.checked_add(self.height).is_none()
        {
            return Err(super::invalid("Invalid blocked region"));
        }
        Ok(())
    }
}

fn app_ids<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let mut ids = Vec::<String>::deserialize(deserializer)?;
    for id in &mut ids {
        // Keep control characters visible to validation, even at the edges.
        let trimmed = id.trim_matches(|c: char| c.is_whitespace() && !c.is_control());
        if trimmed.len() != id.len() {
            *id = trimmed.to_owned();
        }
    }
    Ok(ids)
}
