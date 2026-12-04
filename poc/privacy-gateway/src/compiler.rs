use std::{fmt, str::FromStr};

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::{scrubber::PrivacyDiff, vault::Vault};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Perspective {
    #[default]
    Daily,
    Weekly,
    Handoff,
}

impl FromStr for Perspective {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "daily" => Ok(Self::Daily),
            "weekly" => Ok(Self::Weekly),
            "handoff" => Ok(Self::Handoff),
            _ => Err(anyhow!("perspective must be daily, weekly, or handoff")),
        }
    }
}

impl fmt::Display for Perspective {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Handoff => "handoff",
        })
    }
}

#[derive(Deserialize, Serialize)]
struct RequestData {
    perspective: Perspective,
    sessions: Vec<String>,
}

/// Only the privacy pipeline can construct a backend request. The local diff is separate.
#[derive(Serialize)]
#[serde(transparent)]
pub struct PreparedCompilation(RequestData);

#[derive(Serialize)]
pub struct SessionDiff {
    pub session_index: usize,
    #[serde(flatten)]
    pub hit: PrivacyDiff,
}

impl PreparedCompilation {
    pub fn prepare(
        vault: &Vault,
        perspective: Perspective,
        sessions: &[String],
    ) -> Result<(Self, Vec<SessionDiff>)> {
        ensure!(
            sessions.iter().any(|text| !text.trim().is_empty()),
            "provide at least one nonempty session"
        );
        let redactor = vault.redactor()?;
        let mut diff = Vec::new();
        let sessions = sessions
            .iter()
            .enumerate()
            .map(|(session_index, text)| {
                let scrubbed = redactor.protect(text);
                diff.extend(
                    scrubbed
                        .diff
                        .into_iter()
                        .map(|hit| SessionDiff { session_index, hit }),
                );
                scrubbed.text
            })
            .collect();
        Ok((
            Self(RequestData {
                perspective,
                sessions,
            }),
            diff,
        ))
    }

    pub fn perspective(&self) -> Perspective {
        self.0.perspective
    }

    pub fn sessions(&self) -> &[String] {
        &self.0.sessions
    }

    pub(crate) fn load(vault: &Vault, stored: &str) -> Result<Self> {
        let request: RequestData = serde_json::from_str(stored)?;
        let (request, _) = Self::prepare(vault, request.perspective, &request.sessions)?;
        Ok(request)
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "perspective", rename_all = "snake_case")]
pub enum Compilation {
    Daily {
        brief: String,
        sweet_spot: String,
        evidence: Vec<String>,
        commitments: Vec<String>,
    },
    Weekly {
        summary: String,
        highlights: Vec<String>,
        commitments: Vec<String>,
    },
    Handoff {
        status: String,
        next_steps: Vec<String>,
        open_questions: Vec<String>,
    },
}

impl Compilation {
    pub fn perspective(&self) -> Perspective {
        match self {
            Self::Daily { .. } => Perspective::Daily,
            Self::Weekly { .. } => Perspective::Weekly,
            Self::Handoff { .. } => Perspective::Handoff,
        }
    }

    pub(crate) fn protect(&mut self, vault: &Vault) -> Result<()> {
        let redactor = vault.redactor()?;
        self.map_text(|text| redactor.protect(text).text, true);
        Ok(())
    }

    pub(crate) fn rehydrate(&mut self, vault: &Vault) -> Result<()> {
        let rehydrate = vault.rehydrator()?;
        self.map_text(rehydrate, false);
        Ok(())
    }

    fn map_text(&mut self, map: impl Fn(&str) -> String, include_brief: bool) {
        let map_list = |fields: &mut Vec<String>| {
            for field in fields {
                *field = map(field);
            }
        };
        match self {
            Self::Daily {
                brief,
                sweet_spot,
                evidence,
                commitments,
            } => {
                if include_brief {
                    *brief = map(brief);
                }
                *sweet_spot = map(sweet_spot);
                map_list(evidence);
                map_list(commitments);
            }
            Self::Weekly {
                summary,
                highlights,
                commitments,
            } => {
                *summary = map(summary);
                map_list(highlights);
                map_list(commitments);
            }
            Self::Handoff {
                status,
                next_steps,
                open_questions,
            } => {
                *status = map(status);
                map_list(next_steps);
                map_list(open_questions);
            }
        }
    }
}
