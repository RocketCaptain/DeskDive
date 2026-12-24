use super::{Action, ControlError, Duration, Reason, Target, Update, Work, gate};
use crate::control::ExecutionMode;
use crate::desktop::{InterventionSource, TextEntryEvidence};
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("click") || gate::destructive(intent) =>
        {
            let query = if target.trim().is_empty() {
                intent
            } else {
                target
            };
            is_explicit_query(query)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Text(_) => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    Plan(crate::control::ResolvedAction),
    Review { review_id: u64 },
    Block(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub review_id: u64,
    pub repeated: bool,
    pub visual_context: bool,
}

// A risk check needs fresh evidence without replacing a caller's observation.
async fn risk_capture(work: &mut Work) -> Result<super::Observation, ControlError> {
    let request = work.capture_request.clone();
    if work.last.is_some() {
        work.capture_raw(request, None).await
    } else {
        work.capture(request).await
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        super::ControlValidation::update(update)?;
        let mode = work.ctx.execution_mode;
        if mode == ExecutionMode::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        if mode == ExecutionMode::DryRun {
            let frame = work.before().await?;
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        let entry = if gate::protected_entry(update)
            && work
                .desktop
                .capabilities()
                .intervention
                .is_some_and(|monitor| monitor.source == InterventionSource::QuartzEventTap)
        {
            match work.wait(work.desktop.text_entry_evidence()).await? {
                TextEntryEvidence::Clear => Some(TextEntryEvidence::Clear),
                focus @ TextEntryEvidence::UnknownFocus { .. } => Some(focus),
                TextEntryEvidence::Protected | TextEntryEvidence::Unavailable => {
                    return Ok(AdmissionDecision::Block("Text entry blocked".into()));
                }
            }
        } else {
            None
        };
        let floor = if mode == ExecutionMode::StepConfirm
            || matches!(entry, Some(TextEntryEvidence::UnknownFocus { .. }))
        {
            true
        } else if gate::single_backspace(update) {
            !gate::editable(&work.capture(work.capture_request.clone()).await?)
        } else {
            gate::requires_review(update)
        };
        // A decider never receives an opportunity to waive the mandatory floor.
        if !floor {
            let (editable, frame) = match update {
                Update::Ready(Action::Text(_)) if mode == ExecutionMode::Standard => {
                    // Focus evidence is optional: unavailable capture stays None (fail-closed)
                    // instead of aborting before execution or post-action verification.
                    let editable = match risk_capture(work).await {
                        Ok(obs) => Some(gate::editable(&obs)),
                        Err(ControlError::Desktop(_)) => None,
                        Err(error) => return Err(error),
                    };
                    (editable, None)
                }
                Update::Ready(Action::Click {
                    target: Target::Point(_),
                    ..
                }) if self.visual_context => (None, Some(risk_capture(work).await?.frame)),
                _ => (None, None),
            };
            let input = RiskInput {
                update: update.clone(),
                frame,
            };
            let request = work.risk_request.clone();
            match work
                .decide(|decider, ctx| decider.risk_escalation_with_request(ctx, input, editable, request))
                .await
            {
                Ok(RiskEscalation::Allow) => return Ok(AdmissionDecision::Allow),
                Ok(RiskEscalation::Review) | Err(ModelError::DeadlineExceeded) => {}
                Err(ModelError::Transport(reason)) => {
                    tracing::warn!(%reason, "Risk advice unavailable, requesting review");
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            work.decider_calls_saved += 1;
        }
        work.entry = entry;
        Ok(AdmissionDecision::Review {
            review_id: self.review_id,
        })
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}
