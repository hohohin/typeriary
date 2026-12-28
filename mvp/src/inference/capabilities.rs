use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

use crate::inference::routing::LogRetentionPolicy;

/// Cache key scoping discovered model capabilities strictly (RFC §6).
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct CapabilityKey {
    pub service_identity: String,
    pub model_id: String,
    pub build_version: String,
    pub routing_revision: u64,
}

impl CapabilityKey {
    pub fn new(
        service_identity: impl Into<String>,
        model_id: impl Into<String>,
        build_version: impl Into<String>,
        routing_revision: u64,
    ) -> Self {
        Self {
            service_identity: service_identity.into(),
            model_id: model_id.into(),
            build_version: build_version.into(),
            routing_revision,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputSupport {
    JsonSchema,
    JsonObject,
    PromptJson,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub supports_enable_thinking: Option<bool>,
    #[serde(default)]
    pub supports_reasoning_effort: Option<bool>,
    #[serde(default)]
    pub supports_thinking_param: Option<bool>,
    pub supports_reasoning_content: Option<bool>,
    pub structured_output: Option<StructuredOutputSupport>,
    pub effective_ctx_size: Option<u32>,
    pub supports_stream_options: Option<bool>,
    pub supports_strata_unload: Option<bool>,
    pub log_policy: LogRetentionPolicy,
    pub detected_at_ms: u64,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            supports_enable_thinking: None,
            supports_reasoning_effort: None,
            supports_thinking_param: None,
            supports_reasoning_content: None,
            structured_output: None,
            effective_ctx_size: None,
            supports_stream_options: None,
            supports_strata_unload: None,
            log_policy: LogRetentionPolicy::Unknown,
            detected_at_ms: 0,
        }
    }
}

impl ModelCapabilities {
    /// Applies a limited downgrade ONLY for known optional protocol fields rejected by HTTP 400
    /// (RFC §6). Never removes privacy, context-limit, or translation-quality constraints.
    pub fn apply_unsupported_field_downgrade(&mut self, field: &str) -> bool {
        match field {
            "chat_template_kwargs.enable_thinking" | "chat_template_kwargs" => {
                self.supports_enable_thinking = Some(false);
                true
            }
            "reasoning_effort" => {
                self.supports_reasoning_effort = Some(false);
                true
            }
            "thinking" => {
                self.supports_thinking_param = Some(false);
                true
            }
            "response_format.json_schema" => {
                self.structured_output = Some(StructuredOutputSupport::JsonObject);
                true
            }
            "response_format.json_object" => {
                self.structured_output = Some(StructuredOutputSupport::PromptJson);
                true
            }
            "stream_options" => {
                self.supports_stream_options = Some(false);
                true
            }
            _ => false,
        }
    }
}

/// Thread-safe capability cache keyed by `(service_identity, model_id, build_version, routing_revision)`.
#[derive(Clone, Default)]
pub struct CapabilityCache {
    inner: Arc<Mutex<HashMap<CapabilityKey, ModelCapabilities>>>,
}

impl CapabilityCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &CapabilityKey) -> Option<ModelCapabilities> {
        self.inner.lock().ok()?.get(key).cloned()
    }

    pub fn insert(&self, key: CapabilityKey, caps: ModelCapabilities) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(key, caps);
        }
    }

    pub fn invalidate_service(&self, service_identity: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.retain(|k, _| k.service_identity != service_identity);
        }
    }

    pub fn invalidate_routing_revision_below(&self, min_revision: u64) {
        if let Ok(mut map) = self.inner.lock() {
            map.retain(|k, _| k.routing_revision >= min_revision);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut map) = self.inner.lock() {
            map.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |map| map.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_isolates_by_identity_model_build_and_routing_revision() {
        let cache = CapabilityCache::new();
        let k1 = CapabilityKey::new("svc-a", "qwen3.5-9b", "b1", 1);
        let k2 = CapabilityKey::new("svc-a", "qwen3.5-9b", "b1", 2);
        let k3 = CapabilityKey::new("svc-b", "qwen3.5-9b", "b1", 1);
        let k4 = CapabilityKey::new("svc-a", "qwen3.5-4b", "b1", 1);
        let k5 = CapabilityKey::new("svc-a", "qwen3.5-9b", "b2", 1);

        let caps = ModelCapabilities {
            supports_enable_thinking: Some(true),
            structured_output: Some(StructuredOutputSupport::JsonSchema),
            effective_ctx_size: Some(32_768),
            log_policy: LogRetentionPolicy::Disabled,
            ..Default::default()
        };
        cache.insert(k1.clone(), caps.clone());

        assert_eq!(cache.get(&k1), Some(caps));
        assert!(cache.get(&k2).is_none());
        assert!(cache.get(&k3).is_none());
        assert!(cache.get(&k4).is_none());
        assert!(cache.get(&k5).is_none());

        cache.invalidate_routing_revision_below(2);
        assert!(cache.get(&k1).is_none());
    }

    #[test]
    fn downgrade_only_affects_optional_fields() {
        let mut caps = ModelCapabilities {
            supports_enable_thinking: Some(true),
            supports_reasoning_effort: Some(true),
            structured_output: Some(StructuredOutputSupport::JsonSchema),
            supports_stream_options: Some(true),
            effective_ctx_size: Some(32_768),
            ..Default::default()
        };
        assert!(caps.apply_unsupported_field_downgrade("chat_template_kwargs.enable_thinking"));
        assert_eq!(caps.supports_enable_thinking, Some(false));
        assert!(caps.apply_unsupported_field_downgrade("reasoning_effort"));
        assert_eq!(caps.supports_reasoning_effort, Some(false));
        assert!(caps.apply_unsupported_field_downgrade("response_format.json_schema"));
        assert_eq!(
            caps.structured_output,
            Some(StructuredOutputSupport::JsonObject)
        );
        assert!(caps.apply_unsupported_field_downgrade("response_format.json_object"));
        assert_eq!(
            caps.structured_output,
            Some(StructuredOutputSupport::PromptJson)
        );
        assert!(caps.apply_unsupported_field_downgrade("stream_options"));
        assert_eq!(caps.supports_stream_options, Some(false));
        assert!(!caps.apply_unsupported_field_downgrade("max_tokens"));
        assert_eq!(caps.effective_ctx_size, Some(32_768));
    }
}
