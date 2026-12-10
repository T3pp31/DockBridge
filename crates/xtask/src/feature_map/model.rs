use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(super) struct FeatureMap {
    pub(super) verification: BTreeMap<String, VerificationProfile>,
    #[serde(rename = "feature")]
    pub(super) features: Vec<Feature>,
}

#[derive(Debug, Deserialize)]
pub(super) struct VerificationProfile {
    pub(super) description: String,
    pub(super) command: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Feature {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) user_goal: String,
    pub(super) entry_points: Vec<String>,
    pub(super) implementation: Vec<String>,
    pub(super) verification: Vec<String>,
    pub(super) test_ids: Vec<String>,
}
