//! Physical-call admission and settlement shared by planning and compression.
use super::*;
use crate::goal::GoalUsage;
use crate::subagent::reservation::{CallAdmission, DelegationCallKind, DelegationCallReservation};

#[cfg(test)]
use crate::subagent::budget::BudgetDimension;
use crate::subagent::reservation::CallRejection;

#[cfg(test)]
fn exhausted() -> AgentError {
    CallRejection::Budget(BudgetDimension::ModelTokens).into_error()
}

#[inline(never)]
pub(super) fn is_admission_rejected(error: &AgentError) -> bool {
    CallRejection::from_error(error).is_some()
}

// Bounded records transfer as one owned value across admission and claim.
#[allow(clippy::large_enum_variant)]
enum Accounting {
    Delegation(DelegationCallReservation),
    Goal(String),
    Untracked,
}

pub(super) struct PhysicalCall {
    accounting: Accounting,
    upper: GoalUsage,
    started: std::time::Instant,
}

/// Every physical retry has its own logical id. Replaying an admitted identity
/// is reconciled by the provider ledger, never by starting another provider call.
async fn reserve(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    logical_id: &str,
    kind: DelegationCallKind,
    digest: &str,
    upper: GoalUsage,
) -> Result<PhysicalCall, AgentError> {
    let accounting = match deps
        .session_seam
        .reserve_delegation_call(session, logical_id, kind, digest, upper, &(deps.clock)())
        .await?
    {
        CallAdmission::Reserved(receipt) => Accounting::Delegation(receipt),
        CallAdmission::Rejected(reason) => return Err(reason.into_error()),
        CallAdmission::Untracked if session.agent_role.subagent().is_some() => {
            return Err(crate::subagent::invalid(
                "a subagent call requires its activation quota",
            ));
        }
        CallAdmission::Untracked if session.trigger_origin == TriggerOrigin::GoalContinuation => {
            crate::future::phase(|| reserve_direct_goal(deps, session, logical_id, upper)).await?;
            Accounting::Goal(logical_id.into())
        }
        CallAdmission::Untracked => Accounting::Untracked,
    };
    Ok(PhysicalCall {
        accounting,
        upper,
        started: std::time::Instant::now(),
    })
}

async fn reserve_direct_goal(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    logical_id: &str,
    upper: GoalUsage,
) -> Result<(), AgentError> {
    let goal = deps.session_seam.load_claimed_goal(session).await?;
    if (deps.clock)()
        .parse::<jiff::Timestamp>()
        .map_err(|_| crate::subagent::invalid("invalid call clock"))?
        .as_millisecond() as u64
        >= goal.deadline_unix_ms
    {
        return Err(CallRejection::SourceExpired.into_error());
    }
    match goal.available_for(upper) {
        Ok(()) => {}
        Err(crate::goal::GoalError::BudgetExceeded) => {
            return Err(CallRejection::Budget(
                goal.exhausted_dimension(upper)
                    .map_err(|_| crate::subagent::invalid("invalid goal budget"))?,
            )
            .into_error());
        }
        Err(_) => return Err(crate::subagent::invalid("invalid source goal budget")),
    }
    if let Err(error) = deps
        .session_seam
        .reserve_goal_budget(session, logical_id, upper, &(deps.clock)())
        .await
    {
        let latest = deps.session_seam.load_claimed_goal(session).await?;
        if latest.available_for(upper) == Err(crate::goal::GoalError::BudgetExceeded) {
            return Err(CallRejection::Budget(
                latest
                    .exhausted_dimension(upper)
                    .map_err(|_| crate::subagent::invalid("invalid goal budget"))?,
            )
            .into_error());
        }
        return Err(error);
    }
    Ok(())
}

/// Hash the exact neutral request, including steering and provider cache input.
/// The byte bound is conservative and the output cap only narrows model config.
pub(super) async fn reserve_model(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    request: &mut ModelRequest,
    logical_id: &str,
    kind: DelegationCallKind,
) -> Result<PhysicalCall, AgentError> {
    if request.delegation_call.is_some() {
        return Err(crate::subagent::invalid(
            "model request already carries a call reservation",
        ));
    }
    let original_output_cap = request.caller_output_hard_cap;
    let (digest, mut upper) =
        prepare_model_budget(request, deps.model.model_output_token_limit(request)?)?;
    if let Some(input_tokens) = deps.model.model_input_token_upper_bound(request)? {
        upper.input_tokens = input_tokens;
    }
    let admitted = reserve(deps, session, logical_id, kind, &digest, upper).await?;
    match &admitted.accounting {
        Accounting::Delegation(receipt) => request.delegation_call = Some(receipt.clone()),
        Accounting::Untracked => request.caller_output_hard_cap = original_output_cap,
        Accounting::Goal(_) => {}
    }
    Ok(admitted)
}

fn prepare_model_budget(
    request: &mut ModelRequest,
    output_cap: i64,
) -> Result<(String, GoalUsage), AgentError> {
    if output_cap <= 0 {
        return Err(crate::subagent::invalid("invalid model budget output cap"));
    }
    // The reserved output bound must also constrain the actual provider request.
    request.caller_output_hard_cap = Some(output_cap);
    let has_images = request
        .messages
        .iter()
        .any(|message| !message.image_data_urls.is_empty());
    let (digest, total) = if has_images {
        let format = match &request.response_format {
            crate::prompt::ResponseFormatSpec::None => serde_json::json!({"type": "none"}),
            crate::prompt::ResponseFormatSpec::JsonObject => {
                serde_json::json!({"type": "json_object"})
            }
            crate::prompt::ResponseFormatSpec::JsonSchema { name, schema } => {
                serde_json::json!({"type": "json_schema", "name": name, "schema": schema})
            }
        };
        let neutral = serde_json::json!({
            "messages": request.messages, "tools": request.tools, "tool_choice": request.tool_choice,
            "image_input": request.tool_requirements.image_input, "response_format": format,
            "use_case": format!("{:?}", request.use_case), "output_cap": request.caller_output_hard_cap,
            "previous_cache_projection": request.previous_cache_projection,
            "result_views":request.result_locators.iter().filter(|l|l.replay!=crate::model_context::tool_history::Replay::Full).map(|l|(&l.message_id,&l.replay)).collect::<Vec<_>>(),
        });
        let bytes = serde_json::to_vec(&neutral)
            .map_err(|_| crate::subagent::invalid("model budget request cannot be serialized"))?;
        let total = crate::schedule::model_usage::image_request_reservation(
            &neutral,
            output_cap as u64,
            request
                .messages
                .iter()
                .flat_map(|message| message.image_data_urls.iter().map(String::as_str)),
        )
        .ok_or_else(|| crate::subagent::invalid("model budget arithmetic overflow"))?;
        (format!("{:x}", Sha256::digest(&bytes)), total)
    } else {
        #[derive(serde::Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum NeutralFormat<'a> {
            None,
            JsonObject,
            JsonSchema {
                name: &'a str,
                schema: &'a serde_json::Value,
            },
        }
        #[derive(serde::Serialize)]
        struct NeutralRequest<'a> {
            image_input: bool,
            messages: &'a [crate::chat::ChatMessage],
            output_cap: Option<i64>,
            previous_cache_projection: Option<&'a crate::prompt_cache::WireObservation>,
            response_format: NeutralFormat<'a>,
            result_views: Vec<(&'a str, &'a crate::model_context::tool_history::Replay)>,
            tool_choice: crate::chat::ToolChoice,
            tools: &'a [crate::chat::ToolSpec],
            use_case: String,
        }
        struct Sha256Writer {
            hasher: Sha256,
            len: usize,
        }
        impl std::io::Write for Sha256Writer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.len = self.len.checked_add(buf.len()).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "model budget arithmetic overflow",
                    )
                })?;
                self.hasher.update(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let response_format = match &request.response_format {
            crate::prompt::ResponseFormatSpec::None => NeutralFormat::None,
            crate::prompt::ResponseFormatSpec::JsonObject => NeutralFormat::JsonObject,
            crate::prompt::ResponseFormatSpec::JsonSchema { name, schema } => {
                NeutralFormat::JsonSchema { name, schema }
            }
        };
        let neutral = NeutralRequest {
            image_input: request.tool_requirements.image_input,
            messages: &request.messages,
            output_cap: request.caller_output_hard_cap,
            previous_cache_projection: request.previous_cache_projection.as_ref(),
            response_format,
            result_views: request
                .result_locators
                .iter()
                .filter(|l| l.replay != crate::model_context::tool_history::Replay::Full)
                .map(|l| (l.message_id.as_str(), &l.replay))
                .collect(),
            tool_choice: request.tool_choice,
            tools: &request.tools,
            use_case: format!("{:?}", request.use_case),
        };
        let mut writer = Sha256Writer {
            hasher: Sha256::new(),
            len: 0,
        };
        serde_json::to_writer(&mut writer, &neutral)
            .map_err(|_| crate::subagent::invalid("model budget request cannot be serialized"))?;
        let frames = 1u64
            .checked_add(u64::try_from(request.messages.len()).unwrap_or(u64::MAX))
            .and_then(|sum| sum.checked_add(u64::try_from(request.tools.len()).unwrap_or(u64::MAX)))
            .ok_or_else(|| crate::subagent::invalid("model budget arithmetic overflow"))?;
        let total = u64::try_from(writer.len)
            .ok()
            .and_then(|len| len.checked_add(frames.checked_mul(1024)?))
            .and_then(|sum| sum.checked_add(output_cap as u64))
            .ok_or_else(|| crate::subagent::invalid("model budget arithmetic overflow"))?;
        (format!("{:x}", writer.hasher.finalize()), total)
    };
    let upper = GoalUsage {
        input_tokens: total
            .checked_sub(output_cap as u64)
            .ok_or_else(|| crate::subagent::invalid("model budget arithmetic overflow"))?,
        output_tokens: output_cap as u64,
        model_calls: 1,
        active_time_ms: 600_000,
        ..GoalUsage::default()
    };
    Ok((digest, upper))
}

fn known_model_usage(
    result: &Result<crate::chat::ModelTurn, AgentError>,
    elapsed_ms: u64,
) -> Option<GoalUsage> {
    let turn = result.as_ref().ok()?;
    crate::subagent::reservation::known_model_usage(turn.usage, elapsed_ms)
}

pub(super) async fn settle_model(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    call: PhysicalCall,
    result: &Result<crate::chat::ModelTurn, AgentError>,
) -> Result<(), AgentError> {
    settle_model_with_outcome(deps, session, call, result, false).await
}

pub(super) async fn settle_model_with_outcome(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    call: PhysicalCall,
    result: &Result<crate::chat::ModelTurn, AgentError>,
    speculative_aborted: bool,
) -> Result<(), AgentError> {
    let elapsed = u64::try_from(call.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let actual = if speculative_aborted {
        None
    } else {
        known_model_usage(result, elapsed)
    };
    match call.accounting {
        Accounting::Delegation(receipt) => {
            let settlement = if speculative_aborted {
                crate::seam::DelegationCallSettlement::SpeculativeAborted
            } else {
                actual.map_or(
                    crate::seam::DelegationCallSettlement::Unknown,
                    crate::seam::DelegationCallSettlement::Known,
                )
            };
            deps.session_seam
                .settle_delegation_call(&receipt, settlement, &(deps.clock)())
                .await
        }
        Accounting::Goal(id) => {
            let usage = if speculative_aborted {
                GoalUsage::default()
            } else {
                actual.unwrap_or(GoalUsage {
                    active_time_ms: elapsed,
                    ..call.upper
                })
            };
            deps.session_seam
                .settle_goal_budget(session, &id, usage, &(deps.clock)())
                .await
        }
        Accounting::Untracked => Ok(()),
    }
}

/// Count each returned invocation once, even if protocol validation later rejects
/// it. Actual device permission and dispatch still use their existing authority.
pub(super) async fn charge_tool(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    turn_id: &str,
    call: &crate::chat::ToolCall,
) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec(&(
        call.id.as_str(),
        call.name.as_str(),
        call.arguments_json.as_str(),
    ))
    .map_err(|_| crate::subagent::invalid("tool budget request cannot be serialized"))?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    let id = format!("tool:{turn_id}:{}", &digest[..24]);
    let charge = GoalUsage {
        tool_calls: 1,
        ..GoalUsage::default()
    };
    let admitted = reserve(
        deps,
        session,
        &id,
        DelegationCallKind::Tool,
        &digest,
        charge,
    )
    .await?;
    match admitted.accounting {
        Accounting::Delegation(receipt) => {
            deps.session_seam
                .settle_delegation_call(
                    &receipt,
                    crate::seam::DelegationCallSettlement::Known(charge),
                    &(deps.clock)(),
                )
                .await
        }
        Accounting::Goal(id) => {
            deps.session_seam
                .settle_goal_budget(session, &id, charge, &(deps.clock)())
                .await
        }
        Accounting::Untracked => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_budget_caps_the_actual_output_and_covers_rendered_framing() {
        for (configured, expected) in [(None, 128_000), (Some(256), 256), (Some(32_768), 32_768)] {
            let mut request = ModelRequest::text_only(
                vec![crate::chat::ChatMessage::text(
                    "budget-input",
                    crate::chat::ChatRole::User,
                    "hello",
                )],
                crate::prompt::ResponseFormatSpec::None,
            );
            request.caller_output_hard_cap = configured;
            let (_, upper) = prepare_model_budget(&mut request, expected).unwrap();
            assert_eq!(request.caller_output_hard_cap, Some(expected));
            assert_eq!(upper.output_tokens, expected as u64);
            let wire = serde_json::json!({"model": "pinned-model", "messages": [{"role": "user", "content": "hello"}], "max_tokens": expected});
            let units =
                crate::schedule::model_usage::text_request_reservation(&wire, expected as u64)
                    .unwrap();
            assert!(upper.total_tokens().unwrap() >= units);
        }
        for invalid in [0, -1] {
            let mut request =
                ModelRequest::text_only(Vec::new(), crate::prompt::ResponseFormatSpec::None);
            request.caller_output_hard_cap = Some(invalid);
            assert!(prepare_model_budget(&mut request, invalid).is_err());
        }
    }

    #[test]
    fn unknown_usage_never_becomes_a_free_or_estimated_settlement() {
        let mut turn = crate::chat::ModelTurn::default();
        turn.usage.input_tokens = Some(10);
        assert_eq!(known_model_usage(&Ok(turn.clone()), 7), None);
        turn.usage.output_tokens = Some(2);
        turn.usage.cache_read_tokens = Some(-1);
        assert_eq!(known_model_usage(&Ok(turn.clone()), 7), None);
        turn.usage.cache_read_tokens = Some(3);
        let actual = known_model_usage(&Ok(turn), 7).unwrap();
        assert_eq!(actual.total_tokens(), Some(15));
        assert_eq!(actual.model_calls, 1);
        assert_eq!(actual.active_time_ms, 7);
        assert_eq!(known_model_usage(&Err(exhausted()), 7), None);
    }

    #[test]
    fn streaming_text_budget_matches_text_reservation_and_is_deterministic() {
        let mut req = ModelRequest::text_only(
            vec![ChatMessage::text("m1", ChatRole::User, "hello world")],
            crate::prompt::ResponseFormatSpec::None,
        );
        let (d1, u1) = prepare_model_budget(&mut req, 512).unwrap();
        let mut req2 = req.clone();
        req2.caller_output_hard_cap = None;
        let (d2, u2) = prepare_model_budget(&mut req2, 512).unwrap();
        assert_eq!(d1, d2);
        assert_eq!(u1, u2);
        assert_eq!(u1.output_tokens, 512);
        assert!(u1.input_tokens > 2048);
    }
}
