//! Local decisions with an optional model-backed fallback.
use super::*;
use crate::control::{Action, ExecutionMode};
use std::time::Duration;

#[derive(Clone)]
pub struct CompositeDecider {
    local: LocalDecider,
    remote: Option<Arc<dyn Decider>>,
    risk_budget: Duration,
}

impl CompositeDecider {
    pub fn new(local: LocalDecider, remote: Option<Arc<dyn Decider>>) -> Self {
        Self { local, remote, risk_budget: Duration::from_millis(250) }
    }

    pub fn with_risk_budget(mut self, timeout_ms: Option<u64>) -> Self {
        self.risk_budget = Duration::from_millis(timeout_ms.unwrap_or(250).clamp(100, 2000));
        self
    }
}

pub fn build(
    profile: &ProfileConfig,
    key: Option<&str>,
    wake_words: Vec<String>,
) -> Result<Arc<dyn Decider>, ModelError> {
    let local = LocalDecider { wake_words };
    match profile.adapter.as_str() {
        "local" => Ok(Arc::new(local)),
        "disabled" => super::build(profile, key),
        _ => Ok(Arc::new(CompositeDecider::new(
            local,
            Some(super::build(profile, key)?),
        ))),
    }
}

impl Decider for CompositeDecider {
    fn addressability(&self, ctx: Ctx, transcript: String) -> Decision<AddressabilityVerdict> {
        self.addressability_with_context(ctx, transcript, Vec::new())
    }
    fn addressability_with_context(
        &self,
        ctx: Ctx,
        transcript: String,
        lines: Vec<String>,
    ) -> Decision<AddressabilityVerdict> {
        let lines = recent(lines);
        let local =
            self.local
                .addressability_with_context(ctx.clone(), transcript.clone(), lines.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            match (local.await?, remote) {
                (AddressabilityVerdict::Uncertain, Some(remote)) => {
                    remote
                        .addressability_with_context(ctx, transcript, lines)
                        .await
                }
                (verdict, _) => Ok(verdict),
            }
        })
    }
    fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
        let local = self.local.verify_frames(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            match (local.await?, remote) {
                (Verdict::Uncertain { .. }, Some(remote)) => remote.verify_frames(ctx, input).await,
                (verdict, _) => Ok(verdict),
            }
        })
    }
    fn assess_condition(&self, ctx: Ctx, input: ConditionInput) -> Decision<ConditionVerdict> {
        let Some(remote) = self.remote.clone() else {
            return self.local.assess_condition(ctx, input);
        };
        Box::pin(async move {
            let decision = remote.assess_condition(ctx.clone(), input);
            Ok(cancellable(&ctx, decision)
                .await
                .unwrap_or_else(|_| ConditionVerdict::Uncertain {
                    reason: "Visual condition check unavailable".into(),
                }))
        })
    }

    fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        self.risk_escalation_with_focus(ctx, input, None)
    }

    fn risk_escalation_with_focus(
        &self,
        ctx: Ctx,
        input: RiskInput,
        editable: Option<bool>,
    ) -> Decision<RiskEscalation> {
        self.risk_escalation_with_request(ctx, input, editable, None)
    }

    fn risk_escalation_with_request(
        &self,
        mut ctx: Ctx,
        input: RiskInput,
        editable: Option<bool>,
        request: Option<RiskRequest>,
    ) -> Decision<RiskEscalation> {
        let local = self.local.risk_escalation(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        let risk_budget = self.risk_budget;
        Box::pin(async move {
            let verdict = local.await?;
            let Some(remote) = remote else {
                return Ok(verdict);
            };
            if verdict == RiskEscalation::Review {
                return Ok(verdict);
            }
            if ctx.execution_mode == ExecutionMode::Standard {
                let routine = match &input.update {
                    Update::Ready(Action::Move { .. } | Action::Scroll { .. }) => true,
                    Update::Ready(Action::Text(text)) => {
                        editable == Some(true)
                            && !text.is_empty()
                            && !text.chars().any(char::is_control)
                    }
                    Update::SemanticAction { intent, .. } if intent == "launch_app" => {
                        request.as_ref().is_some_and(|r| r.exact_local_launch)
                    }
                    _ => false,
                };
                if routine {
                    return Ok(RiskEscalation::Allow);
                }
                ctx.deadline = ctx
                    .deadline
                    .min(tokio::time::Instant::now() + risk_budget);
            }
            let decision = remote.risk_escalation_with_request(ctx.clone(), input, editable, request);
            match cancellable(&ctx, decision).await {
                Err(ModelError::Cancelled) if ctx.cancellation_token.is_cancelled() => {
                    Err(ModelError::Cancelled)
                }
                Err(_) => Ok(RiskEscalation::Review),
                Ok(verdict) => Ok(verdict),
            }
        })
    }
    fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
        let local = self.local.rerank_candidates(ctx.clone(), input.clone());
        let remote = self.remote.clone();
        Box::pin(async move {
            let count = input.candidates.len();
            let verdict = match (local.await?, remote) {
                (RerankVerdict::Uncertain, Some(remote)) => {
                    remote.rerank_candidates(ctx, input).await?
                }
                (verdict, _) => verdict,
            };
            Ok(match verdict {
                RerankVerdict::Selected { index } if index >= count => RerankVerdict::Uncertain,
                other => other,
            })
        })
    }
}
