#!/usr/bin/env python3
"""Enforce current stack hard limits and required execution coverage."""
import argparse
import re
import subprocess
import sys
import consumer
import report
from pathlib import Path

HERE = Path(__file__).resolve().parent
REQUIRED = {
    'lcxbox-agent-desk-server': [],
    'desk-office-batch': [
        r'^desk_office_batch::iwork_read::pages$',
        r'^desk_office_batch::iwork_read::numbers$',
        r'^desk_office_batch::iwork_read::keynote$',
        r'^desk_office_batch::xlsx_native_merge::merge$',
    ],
    'desk-agent-protocol': [
        '^desk_agent_protocol::ai_agent::memory.*MemoryDraft.*validate_with_limits$',
        '^desk_agent_protocol::ai_agent::memory.*MemoryWriteRequest.*validate_with_limits$',
        '^desk_agent_protocol::ai_agent::history.*ConversationSearchRequest.*validate_with_limits$',
    ],
    'desk-signal-facade': [
        '^desk_signal_facade::controller::ai_agent_session::project_snapshot_message_page$',
        '^desk_signal_facade::controller::ai_agent_session::project_snapshot_message_window$',
        'desk_signal_facade::controller::ai_agent_session::SnapshotMessagePageProjection.*with_citations$',
    ],
    'desk-agent-data-store': [
        '^desk_agent_data_store::memory_write::commit_id$',
        '^desk_agent_data_store::memory_write::result$',
        '^desk_agent_data_store::projection::decode_row$',
        '^desk_agent_data_store::retrieval_cache::decode_row$',
        '^desk_agent_data_store::memory_control::project_receipt$',
    ],
    'desk-diagnose-core': [
        '^desk_diagnose_core::owner_question::insert_result$',
        '^desk_diagnose_core::owner_question::begin_goal_reply$',
        '^desk_diagnose_core::model_input::check_at$',
        '^desk_diagnose_core::ai_agent::data_tools::(?:decode_error|parse_impl|forget_batch)$',
        '^desk_diagnose_core::ui_model_ids::project_request$',
        '^desk_diagnose_core::ui_model_ids::resolve_session_call_with_context$',
        '^desk_diagnose_core::(?:ui_references::UiReferenceState|file_handles::_<impl desk_diagnose_core::ui_references::UiReferenceState>)::observe_file_history_with_archive$',
        '^desk_diagnose_core::file_handles::file$',
        '^desk_diagnose_core::file_handles::remember_call$',
        '^desk_diagnose_core::provider_preflight::text_file::restore_changes::freeze_restore_input$',
        '^desk_diagnose_core::provider_preflight::text_file::restore_changes::review_restore_input$',
        '^desk_diagnose_core::provider_preflight::text_file::restore_changes::settle_restore_completion$',
        '^desk_diagnose_core::session::PersistedAgentSession::encode_json_for_storage$',
        '^desk_diagnose_core::session::PersistedAgentSession::is_checkpoint_covered$',
        '^desk_diagnose_core::work_state::build$',
        '^desk_diagnose_core::conversation_history::load_history_page_bounded$',
        '^desk_diagnose_core::agent_loop::assemble_context_request$',
        r'^desk_diagnose_core::agent_loop::compression::apply_checkpoint::_\{\{closure\}\}$',
        r'^desk_diagnose_core::agent_loop::retrieval_accounting::dispatch_legacy::_\{\{closure\}\}$',
        '^desk_diagnose_core::model_input::describe_error_with_schema$',
        '^desk_diagnose_core::request_devices::(?:infer_single_target|resource_devices)$',
        '^desk_diagnose_core::ui_model_ids::resolve_recorded_call$',
        '^desk_diagnose_core::schedule::proposal::creation$',
        '^desk_diagnose_core::schedule::proposal::spec$',
        '^desk_diagnose_core::schedule::proposal::invalid_input$',
        '^desk_diagnose_core::schedule::management_tools::parse$',
        '^desk_diagnose_core::provider_preflight::read::output_digest$',
        '^desk_diagnose_core::provider_preflight::read::error_output_digest$',
        '^desk_diagnose_core::ui_references::UiReferenceState::resolve_conversation_request$',
        '^desk_diagnose_core::ui_model_ids::project_tool_message$',
        '^desk_diagnose_core::conversation_title::request$',
        '^desk_diagnose_core::conversation_title::parse$',
        '^desk_diagnose_core::conversation_title::fallback$',
        r'^desk_diagnose_core::agent_loop::title::generate::_\{\{closure\}\}::_\{\{closure\}\}$',

        '^desk_diagnose_core::ai_agent::data_control::memory_forget::commit_memory_forget_group$',
        '^desk_diagnose_core::ai_agent::data_control::memory_forget::read_memory_forget_group$',
        r'^desk_diagnose_core::agent_loop::agent_data::dispatch_forget::_\{\{closure\}\}$',
        r'^desk_diagnose_core::agent_loop::phases::prepare_iteration_inner::_\{\{closure\}\}$', 'PersistedAgentSession', 'future::boxed',
                           'ContextProtectionSet.*validate_references',
                           '^desk_diagnose_core::schedule::published_input::TaskPromptRetention::validate$',
                           '^desk_diagnose_core::schedule::published_input::is_published_input_label$',
                           '^desk_diagnose_core::ai_agent::native_history::NativeHistoryMetadata::validate$',
                           '^desk_diagnose_core::ai_agent::source::prepare_capture$',
                           '^desk_diagnose_core::ai_agent::source_registry::snapshot::registered_inputs$',
                           '^desk_diagnose_core::ai_agent::source_registry::snapshot::native_control$',],
    'desk-signal': [r'^desk_signal::agent_data_store::memory_control::native::forget_on::_\{\{closure\}\}$',
                    r'^desk_signal::ai_agent_orchestrator::prepare_composed_turn::_\{\{closure\}\}$', 'remote_tool_edge::.*semantic',
                    '^desk_signal::agent_subagent_store::main_save::save_main_delegation_session.*closure',
                    '^desk_signal::agent_subagent_store::main_save::save_main_history_on.*closure',
                    r'^(?:external poll: )?desk_diagnose_core::agent_loop::fresh_task::resume_claimed_fresh_task_turn::_\{\{closure\}\}$',
                    '^desk_diagnose_core::schedule::dispatch::dispatch_continuation.*closure',
                    '^desk_diagnose_core::schedule::dispatch::dispatch_fresh.*closure',
                    'desk_signal::schedule_executor::continuation::ContinuationHost.*ContinuationDispatchHost.*run_turn.*closure',
                    'desk_signal::schedule_executor::fresh::FreshHost.*FreshDispatchHost.*run_turn.*closure',
                    'review_budget::reserve_review_attempt_on', r'^desk_signal::approval_reviewer::call_claimed_permission_review(?:_inner)?::_\{\{closure\}\}$',
                    'agent_model', 'SignalModelSeam', 'capability_grant_store::task_authority::match_current_on',
                    '^desk_signal::agent_data_store::output_archive::gc::collect_actor_transaction.*closure',
                    '^desk_signal::agent_data_store::output_archive::gc::collect_archive_on.*closure',
                    '^desk_signal::agent_data_store::owner_source::history_source_on.*closure',
                    '^desk_signal::agent_data_store::model_sources::validate_history_on.*closure',
                    '^desk_signal::agent_data_store::history::staged::write::write_on.*closure',
                    '^desk_signal::agent_data_store::history::staged::write::write_conversation_on.*closure',
                    '^desk_signal::agent_data_store::history::staged::write::write_binding_on.*closure',
                    r'^desk_agent_data_store::schedule::create::create_task_on::_\{\{closure\}\}$',
                    '^desk_agent_data_store::schedule::create::capture_retrieval_consent_on.*closure',
                    '^desk_agent_data_store::schedule::create::capture_definition_consent_on.*closure',
                    '^desk_signal::schedule_store::fresh_session::_<impl desk_signal::schedule_store::ScheduleStore>::insert_fresh_session_inner.*closure',
                    '^desk_signal::schedule_store::fresh_session::_<impl desk_signal::schedule_store::ScheduleStore>::initialize_fresh_agent_on.*closure',
                    '^desk_signal::schedule_store::fresh_session::_<impl desk_signal::schedule_store::ScheduleStore>::owner_prompt_retention_on.*closure',
                    '^desk_signal::schedule_store::fresh_session::_<impl desk_signal::schedule_store::ScheduleStore>::record_prompt_retention_on.*closure',
                    '^desk_signal::schedule_store::fresh_session::_<impl desk_signal::schedule_store::ScheduleStore>::published_input_retention_on.*closure',
                    '^desk_signal::agent_data_store::visible_history::native::inputs::published_on::.*closure.*closure',
                    '^desk_signal::schedule_store::fresh_recovery::_<impl desk_signal::schedule_store::ScheduleStore>::recover_action_free_fresh_task::.*closure.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::recover_action_free_fresh_task_on.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::reconcile_expired_fresh_task.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::settle_expired_fresh_task.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::children::recover.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::permission::recover.*closure',
                    '^desk_signal::capability_grant_store::fresh_recovery::restore_completed_calls.*closure',
                    '^desk_signal::capability_grant_store::fresh_recovery::restore_computer_results_on.*closure',
                    '^desk_signal::capability_grant_store::scheduled_recovery::command::reconcile_inner_on.*closure',
                    '^desk_signal::capability_grant_store::scheduled_recovery::command::validate_command_origin_on.*closure',
                    '^desk_signal::schedule_store::fresh_children_settlement::_<impl desk_signal::schedule_store::ScheduleStore>::settle_fresh_children_wait_with_observer.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::settle_fresh_children_wait_on.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::load_fresh_children_wait.*closure',
                    '^desk_signal::schedule_store::cancel::_<impl desk_signal::schedule_store::ScheduleStore>::cancel_run.*closure',
                    '^desk_signal::schedule_store::cancel::_<impl desk_signal::schedule_store::ScheduleStore>::record_run_cancellation.*closure',
                    '^desk_agent_data_store::schedule::scan::scan_wait_expiry_once::.*closure.*closure',
                    '^desk_agent_data_store::schedule::scan::scan_children_wait_settlement_once::.*closure.*closure',
                    '^desk_signal::agent_subagent_store::main_stop::_<impl desk_signal::agent_subagent_store::SubAgentStore>::stop_for_owner.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::prepare_fresh_children_close.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::close_fresh_children_source.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::persist_fresh_children_close.*closure',
                    '^desk_signal::schedule_store::resume_claim::_<impl desk_signal::schedule_store::ScheduleStore>::claim_continuation_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::claim_continuation_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::prepare_continuation_task_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::bind_continuation_session_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::agent_retrieval_deadline_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::lock_action_session_inner.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::lock_fresh_action_session_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::validate_continuation_action_on.*closure',
                    '^desk_signal::agent_goal_store::claim_slice::.*closure.*closure',
                    '^desk_signal::agent_goal_store::claim_slice_source_on.*closure',
                    '^desk_signal::agent_goal_store::apply_owner_action.*closure',
                    '^desk_signal::agent_goal_store::scheduler_transition.*closure',
                    '^desk_signal::agent_data_store::accept_input_on.*closure',
                    '^desk_signal::agent_run_event_store::SignalAgentRunEventStore::admit_user_input.*closure',
                    '^desk_signal::agent_run_event_store::prepare_input_goals_on.*closure',
                    '^desk_signal::agent_run_event_store::write_input_goal_events_on.*closure',
                    r'^desk_signal::agent_run_event_store::SignalAgentRunEventStore::handled_outcome::_\{\{closure\}\}$', 'agent_goal_store::settle_slice_afterimage',
                    'agent_goal_store::persist_slice_on', 'agent_goal_store::validate_slice_session_on'],
    'lcxbox-agent-desk-manager': [r'^lcxbox_agent_desk_manager::service::agent_data_store::memory_control::native::forget_on::_\{\{closure\}\}$',
                               r'^lcxbox_agent_desk_manager::service::agent_loop_driver::prepare_composed_turn::_\{\{closure\}\}$', 'manager_provider_tools::.*prepare_execution',
                               '^lcxbox_agent_desk_manager::service::agent_subagent_store::main_save::save_main_delegation_session.*closure',
                               '^lcxbox_agent_desk_manager::service::agent_subagent_store::main_save::save_main_history_on.*closure',
                    r'^(?:external poll: )?desk_diagnose_core::agent_loop::fresh_task::resume_claimed_fresh_task_turn::_\{\{closure\}\}$',
                    '^desk_diagnose_core::schedule::dispatch::dispatch_continuation.*closure',
                    '^desk_diagnose_core::schedule::dispatch::dispatch_fresh.*closure',
                    'lcxbox_agent_desk_manager::service::schedule_executor::continuation::ContinuationHost.*ContinuationDispatchHost.*run_turn.*closure',
                    'lcxbox_agent_desk_manager::service::schedule_executor::fresh::FreshHost.*FreshDispatchHost.*run_turn.*closure',
                    'review_budget::reserve_review_attempt_on', r'^lcxbox_agent_desk_manager::service::agent_approval_reviewer::call_claimed_permission_review(?:_inner)?::_\{\{closure\}\}$',
                    'agent_model::.*ModelSeam.*call', 'capability_provider_work::dispatch',
                    'capability_grant_store::task_authority::match_current_on',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::output_archive::gc::collect_actor_transaction.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::output_archive::gc::collect_archive_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::owner_source::history_source_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::model_sources::validate_history_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::history::staged::write::write_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::history::staged::write::write_conversation_on.*closure',
                    r'^desk_agent_data_store::schedule::create::create_task_on::_\{\{closure\}\}$',
                    '^desk_agent_data_store::schedule::create::capture_retrieval_consent_on.*closure',
                    '^desk_agent_data_store::schedule::create::capture_definition_consent_on.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_session::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::insert_fresh_session_inner.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_session::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::initialize_fresh_agent_on.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_session::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::owner_prompt_retention_on.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_session::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::record_prompt_retention_on.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_session::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::published_input_retention_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::visible_history::native::inputs::published_on::.*closure.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_recovery::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::recover_action_free_fresh_task::.*closure.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::recover_action_free_fresh_task_on.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::reconcile_expired_fresh_task.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::settle_expired_fresh_task.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::children::recover.*closure',
                    '^desk_agent_data_store::schedule::fresh_recovery::permission::recover.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::fresh_children_settlement::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::settle_fresh_children_wait_with_observer.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::settle_fresh_children_wait_on.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::load_fresh_children_wait.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::cancel::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::cancel_run.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::cancel::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::record_run_cancellation.*closure',
                    '^desk_agent_data_store::schedule::scan::scan_wait_expiry_once::.*closure.*closure',
                    '^desk_agent_data_store::schedule::scan::scan_children_wait_settlement_once::.*closure.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_subagent_store::main_stop::_<impl lcxbox_agent_desk_manager::service::agent_subagent_store::SubAgentStore>::stop_for_owner.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::prepare_fresh_children_close.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::close_fresh_children_source.*closure',
                    '^desk_agent_data_store::schedule::fresh_children_settlement::persist_fresh_children_close.*closure',
                    '^lcxbox_agent_desk_manager::service::schedule_store::resume_claim::_<impl lcxbox_agent_desk_manager::service::schedule_store::ScheduleStore>::claim_continuation_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::claim_continuation_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::prepare_continuation_task_on.*closure',
                    '^desk_agent_data_store::schedule::resume_claim::bind_continuation_session_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::agent_retrieval_deadline_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::lock_action_session.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::lock_fresh_action_session_on.*closure',
                    '^desk_agent_data_store::schedule::resume_admission::validate_continuation_action_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_goal_store::claim_slice::.*closure.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_goal_store::claim_slice_source_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_goal_store::apply_owner_action.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_goal_store::scheduler_transition.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_data_store::accept_input_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::ManagerRunEventStore::admit_user_input.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::persist_input_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::prepare_input_goals_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::file_scope::_<impl lcxbox_agent_desk_manager::service::agent_run_event_store::ManagerRunEventStore>::update_file_scope_guarded.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::file_scope::load_session_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::file_scope::persist_update_on.*closure',
                    '^lcxbox_agent_desk_manager::service::agent_run_event_store::write_input_goal_events_on.*closure',
                    r'^lcxbox_agent_desk_manager::service::agent_run_event_store::ManagerRunEventStore::read_user_input_state::_\{\{closure\}\}$', 'agent_goal_store::settle_slice_afterimage',
                    'agent_goal_store::persist_slice_on', 'agent_goal_store::validate_slice_session_on'],
}

# Snapshots replace source-driven recovery. Keep execution coverage at adoption,
# current-call authorization and immutable copy-policy resolution.
REQUIRED['desk-diagnose-core'] += [
    '^desk_diagnose_core::ai_agent::read_projection::ReadProjectionProof::snapshot_envelope$',
    '^desk_diagnose_core::ai_agent::seam::AgentModelDataManifest::validate_for$',
    '^desk_diagnose_core::model_input::lenient::(?:normalize_model_turn|AgentTurnIngress::apply)$',
    '^desk_diagnose_core::result_candidates::(?:result_candidates|DeliveredHandles::from_request)$',
    '^desk_diagnose_core::result_candidates::enrich_schema_error$',
    'desk_diagnose_core::device_display::DisplaySink',
    '^desk_diagnose_core::device_display::(?:display_arguments|format_display_arguments)$',
    '^desk_diagnose_core::(?:approval_egress::authorize_permission_review_egress|proposal_review::provenance::command_confirmation_directory_roots)$',
    '^desk_diagnose_core::agent_loop::released_dispatch::(?:refusal|run)',
    '^desk_diagnose_core::command_confirmation::CommandPolicyContext::(?:prepare|raw_snapshot_roots)$',
    '^desk_diagnose_core::approval_review::model_view::(?:permission_action|ReviewModelView::from_candidate)$',
]

for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _path in ['visible_history::snapshot::prepare_on',
                  'visible_history::native::resolve_policy_on',
                  'visible_history::native::citation_roots_on',
                  'visible_history::citations::load_on',
                  'visible_history::native::inputs::owner_text_on',
                  'prior_outputs::validate_on', 'model_gate::authorize_on',
                  'model_gate::output::validate_on']:
        REQUIRED[_package].append('^' + _host + '::agent_data_store::' + _path + '::.*closure.*closure')

# Schedule storage retains its actual native poll, beyond the trait adapter.
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    REQUIRED[_package].append('^_<' + _host + r'::agent_session_store::.* as desk_diagnose_core::seam::SessionSeam>::manage_schedule_tool::_\{\{closure\}\}$')

# Direct writes retain physical ownership and require actual execution polls.
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _operation in ('write', 'write_on'):
        REQUIRED[_package].append('^' + _host + r'::agent_data_store::memory_write::' + _operation + r'::_\{\{closure\}\}$')
    for _path in ('memory_write::apply_on', 'memory_write::sources::load_on', 'memory_write::receipts::collect_on'):
        REQUIRED[_package].append('^desk_agent_data_store::' + _path + r'::_\{\{closure\}\}$')
REQUIRED['desk-signal'].append(r'^desk_signal::model_egress_store::.*read_context_output_with_archive_on::_\{\{closure\}\}$')
REQUIRED['lcxbox-agent-desk-manager'].append(r'^lcxbox_agent_desk_manager::service::ai_call_request::read_context_output_with_archive_on::_\{\{closure\}\}$')

# Naming metadata phases retain the original caller and must expose their real polls.
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _method in ('load_title_limit', 'store_title'):
        REQUIRED[_package].append('^' + _host + r'::agent_session_store::title::.*' + _method + r'::_\{\{closure\}\}::_\{\{closure\}\}$')

# Unsupported snapshots must retain measured retirement execution.
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _path in ('agent_subagent_store::retention::close_root_for_subject_on',
                  'agent_session_store::management::retire_unsupported_for_expiry'):
        suffix = r'::_\{\{closure\}\}::_\{\{closure\}\}$' if 'retire_unsupported' in _path else r'::_\{\{closure\}\}$'
        REQUIRED[_package].append('^' + _host + '::' + _path + suffix)

REQUIRED['desk-diagnose-core'].append('^desk_diagnose_core::permission_grant::apply_automatic_grant_failure$')
REQUIRED['desk-signal'].append(r'^desk_signal::agent_session_store.*decide_permission_request_with_authority::_\{\{closure\}\}$')
REQUIRED['lcxbox-agent-desk-manager'].append(r'^lcxbox_agent_desk_manager::service::agent_permission_store.*decide_with_authority::_\{\{closure\}\}$')

# The hosts instantiate shared discovery, cursor and single-pass execution polls.
for _package in ('desk-signal', 'lcxbox-agent-desk-manager'):
    for _operation in ('due_actors_on', 'claim_on', 'finish_quota_on'):
        REQUIRED[_package].append(
            '^desk_agent_data_store::output_gc::' + _operation + r'::_\{\{closure\}\}::_\{\{closure\}\}$')



# Historical and structured memory reads preserve exact version/source polls in both host contexts.
REQUIRED['desk-diagnose-core'].extend([
    '^desk_diagnose_core::ai_agent::retrieval_response::fit_memory_history$',
    '^desk_diagnose_core::ai_agent::retrieval_response::fit_memory_reads$',
])
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _path in ('memory_read::read_on', 'memory_history::read_on',
                  'memory_view::read_history_on', 'memory_view::read_proof_on'):
        REQUIRED[_package].append('^' + _host + '::agent_data_store::' + _path + r'::_\{\{closure\}\}$')
    for _path in ('head_on', 'page_on', 'scan_on'):
        REQUIRED[_package].append('^desk_agent_data_store::memory_history::' + _path + r'::_\{\{closure\}\}$')


REQUIRED['lcxbox-agent-desk-manager'].append(
    r'^lcxbox_agent_desk_manager::service::capability_grant_store::read_use::.*::read_use::_\{\{closure\}\}$')

# The trait future owns manifest validation after optimized inlining.
for _package, _store in [
        ('desk-signal', 'desk_signal::agent_session_store::SignalAgentSessionStore'),
        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::agent_session_store::AgentSessionStore')]:
    # Both trait entry points delegate response writes to the event-aware store.
    # Signal boxes the transaction inside the store method.
    _depth = 3 if _package == 'desk-signal' else 1
    REQUIRED[_package].append(
        '^' + _store + '::save_response_with_event' + r'::_\{\{closure\}\}' * _depth + '$')
    for _method in ('save', 'save_response'):
        REQUIRED[_package].append(
            '^_<' + _store + ' as desk_diagnose_core::seam::SessionSeam>::' + _method +
            r'::_\{\{closure\}\}$')
    REQUIRED[_package].append(
        '^_<' + _store + r' as desk_diagnose_core::seam::SessionSeam>::agent_data_request_manifest::_\{\{closure\}\}$')


for _package in ('desk-signal', 'lcxbox-agent-desk-manager'):
    REQUIRED[_package].append(r'^desk_signal_facade::service::lease_heartbeat::renew_until_lost::_\{\{closure\}\}::_\{\{closure\}\}$')

# Owner conversation uploads enforce 128 KiB ceiling across core parsing/redaction
# and host admission/storage execution polls.
REQUIRED['desk-diagnose-core'].extend([
    r'^desk_diagnose_core::conversation_attachment::upload::prepare_upload$',
    r'^desk_diagnose_core::conversation_attachment::read::read_page_observed$',
    r'^desk_diagnose_core::conversation_attachment::model_read::text_page_with_references$',
    r'^desk_diagnose_core::conversation_attachment::model_read::text_page_impl(?:::_\{\{closure\}\})?$',
])
for _package, _host in [('desk-signal', 'desk_signal'),
                        ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
    for _method in ('admit_input_uploads', 'take_entered', 'take_request', 'link_request'):
        REQUIRED[_package].append(
            r'^desk_agent_data_store::upload_store::' + _method + r'::_\{\{closure\}\}$')
    for _method in ('insert_in', 'unavailable_attachment_ids'):
        REQUIRED[_package].append(
            '^' + _host + r'::agent_attachment_store::' + _method + r'::_\{\{closure\}\}$')
    REQUIRED[_package].append(
        '^' + _host + r'::agent_run_event_store::enqueue_admitted_input_on::_\{\{closure\}\}$')
for _fn in ('admit_uploads_on', 'persist_upload_tails_on'):
    REQUIRED['desk-signal'].append(
        r'^desk_signal::agent_run_event_store::' + _fn + r'::_\{\{closure\}\}$')


def pinned_future_poll(future):
    symbol = '<core::pin::Pin<alloc::boxed::Box<' + future + '>> as core::future::future::Future>::poll'
    return '^physical: ' + re.escape(symbol) + '$'


def include_v0_impl_paths(pattern, package):
    # v0 prints the concrete self type and method. Legacy also prints the module
    # that contains the impl block; both spellings identify the same method.
    impl = r'((?:desk_signal|lcxbox_agent_desk_manager::service)::\w+)::\w+::_<impl (\1::\w+)>'
    pattern = re.sub(impl, lambda match: '(?:' + match[0] + '|' + match[2] + ')', pattern)
    host = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
    store = 'SignalAgentSessionStore' if package == 'desk-signal' else 'AgentSessionStore'
    for legacy, concrete in (
        ('agent_session_store::title::.*', 'agent_session_store::' + store + '::'),
        ('capability_grant_store::read_use::.*::', 'capability_grant_store::ManagerCapabilityGrantStore::'),
    ):
        if host + '::' + legacy in pattern:
            pattern = pattern.replace(legacy, '(?:' + legacy + '|' + concrete + ')')
    return pattern


def required_patterns(package, profile, binary=False):
    if package == 'lcxbox-agent-desk-server':
        # Windows checks the version in mutate. Unix owns the check in the
        # platform helper; optimized builds may inline it into mutate.
        body = {'darwin': 'mutate_with_hooks', 'linux': 'mutate_with_submit'}.get(sys.platform, 'mutate')
        if profile == 'release' and body != 'mutate':
            body = '(?:' + body + '|mutate)'
        file_frames = [
            r'^lcxbox_agent_desk_server::worker::agent::office_files::preflight$',
            *[r'^lcxbox_agent_desk_server::worker::agent::computer_use_broker::ComputerUseBroker::' + method + '$'
              for app in ('excel', 'word', 'powerpoint')
              for method in (f'inspect_{app}_batch', f'publish_{app}_copy_with_lease')],
            r'^desk_office_batch::xlsx_calculate::calculate',
        ] if profile == 'debug' else [
            r'^lcxbox_agent_desk_server::worker::agent::office_files::(?:preflight|execute_admitted)',
            r'(?:^desk_office_batch::xlsx_calculate::calculate|::publish_excel_copy_with_lease$)',
        ]
        return consumer.required_patterns(package, profile) + file_frames + [
            r'^lcxbox_agent_desk_server::worker::agent::file_reference_store::resolve_directory_target$',
            r'^lcxbox_agent_desk_server::worker::agent::file_reference_store::command_changes::restore$',
            r'^lcxbox_agent_desk_server::worker::agent::file_reference_store::publication::create_recoverable$',
            '^lcxbox_agent_desk_server::worker::agent::file_reference_store::text_mutation::' + body + '$',
        ]
    if binary:
        return consumer.required_patterns(package, profile)
    patterns = list(REQUIRED[package])
    if package in ('desk-signal', 'lcxbox-agent-desk-manager'):
        restore_host = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
        patterns.append(consumer.poll(restore_host + '::file_recovery_scope_store::FileRecoveryScopeStore', 'prepare_dispatch'))
        if package == 'desk-signal':
            patterns.append(r'^desk_signal::remote_tool_edge::completion::project_with_observation$')
        else:
            patterns.append(consumer.poll(restore_host + '::capability_provider_work::ProviderWorkStore', 'accept_computer_completion'))
        patterns.append(consumer.claim_pattern(package))
        host = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
        store = 'SignalAgentSessionStore' if package == 'desk-signal' else 'AgentSessionStore'
        patterns.extend(consumer.poll(host + '::agent_session_store::' + store, method)
                        for method in ('claim_existing', 'claim_new'))
        patterns.append(consumer.poll('desk_agent_data_store::schedule::proposal', 'manage_on'))
        patterns.extend(consumer.approval_stage_polls(package == 'lcxbox-agent-desk-manager'))
        if profile == 'debug':
            patterns.extend(consumer.approval_polls(package == 'lcxbox-agent-desk-manager'))
        else:
            patterns.extend(consumer.approval_store_polls(package == 'lcxbox-agent-desk-manager'))
            if package == 'lcxbox-agent-desk-manager':
                # The optimized ManagerDrain poll constructs the exact dispatch
                # state and invokes its prepare phase inside the existing task.
                dispatch = host + '::agent_approval_dispatch::process_pending_permission_review'
                future = ('<' + host + '::manager_drain::ManagerDrain>::admitted<' +
                          dispatch + '::{closure#0}>::{closure#0}')
                patterns.append('(?:' + consumer.poll(host + '::agent_approval_dispatch',
                                                     'process_pending_permission_review') +
                                '|' + pinned_future_poll(future) + ')')
    if package == 'lcxbox-agent-desk-manager':
        patterns.append(consumer.poll('lcxbox_agent_desk_manager::service::ai_agent', 'run_browser_ai_agent'))
        patterns.extend(consumer.debug_dispatch_patterns(package) if profile == 'debug' else consumer.business_polls(package))
    if package == 'desk-diagnose-core':
        # resolve_device_input owns both direct and permission argument expansion.
        # In optimized host builds LLVM can inline expand_handles into this frame.
        patterns.append(r'^desk_diagnose_core::(?:file_model_input::expand_handles|ui_model_ids::resolve_device_input)$'
                        if profile == 'release' else r'^desk_diagnose_core::file_model_input::expand_handles$')
    if package == 'desk-diagnose-core' and profile == 'debug':
        patterns.append(r'^desk_diagnose_core::agent_loop::task_permission::pause::_\{\{closure\}\}$')
    if package == 'desk-agent-protocol' and profile == 'debug':
        patterns.append('^desk_agent_protocol::ai_agent::memory::validate_draft_limits$')
    if profile != 'release' or package not in ('desk-signal', 'lcxbox-agent-desk-manager'):
        return [include_v0_impl_paths(pattern, package) for pattern in patterns]
    host = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
    # Optimized generic polls are inlined into their unchanged caller-owned phases.
    owners = {
        'memory_read::read_on': '^' + host + r'::agent_data_store::memory_read::read::_\{\{closure\}\}$',
        'memory_write::sources::load_on': '^' + host + r'::agent_data_store::memory_write::write_on::_\{\{closure\}\}$',
        'memory_write::receipts::collect_on': '^' + host + r'::agent_data_store::output_archive::gc::collect_actor_transaction::_\{\{closure\}\}$',
        '::upload_store::link_request::': '^' + host + r'::agent_run_event_store::enqueue_admitted_input_on::_\{\{closure\}\}$',
        '::agent_attachment_store::unavailable_attachment_ids::': '^' + host + r'::(?:agent_loop_driver|ai_agent_orchestrator)::prepare_composed_turn::_\{\{closure\}\}$',
    }
    if package == 'desk-signal':
        # LLVM can inline handled_outcome's body into this concrete poll. The
        # specialization calls validate_append_params, deleted_on, decode_session
        # and ack_from_existing; boxing and drop do not execute the body.
        future = '<desk_signal::agent_run_event_store::SignalAgentRunEventStore>::handled_outcome::{closure#0}'
        owners['::handled_outcome::'] = pinned_future_poll(future)
        for _op in ('admit_input_uploads', 'take_entered', 'take_request'):
            owners['::upload_store::' + _op + '::'] = r'^desk_signal::agent_run_event_store::admit_uploads_on::_\{\{closure\}\}$'
    if package == 'lcxbox-agent-desk-manager':
        for _op in ('admit_input_uploads', 'take_entered', 'take_request'):
            owners['::upload_store::' + _op + '::'] = '^' + host + r'::agent_run_event_store::ManagerRunEventStore::admit_user_input::_\{\{closure\}\}$'
    if package == 'lcxbox-agent-desk-manager':
        # This poll contains fresh_task's authority checks, initial_session,
        # validate_source_context and AgentDataSession::validate in release.
        owners['::fresh_task::resume_claimed_fresh_task_turn::'] = pinned_future_poll(
            'desk_diagnose_core::agent_loop::fresh_task::resume_claimed_fresh_task_turn::{closure#0}')
        # input::drive awaits read_user_input_state. Its concrete poll contains
        # lock_input_subject, decode, input_fingerprint, replay and commit.
        drive = host + '::agent_loop_driver::input::drive::{closure#0}'
        # A scoped owner input is polled inside Tokio's concrete revision scope.
        scoped = ('<tokio::task::task_local::TaskLocalFuture<'
                  'desk_agent_data_store::main_request::steering::Revision, '
                  + drive + '> as core::future::future::Future>::poll')
        owners['::read_user_input_state::'] = (
            '(?:' + pinned_future_poll(drive) + '|^physical: ' + re.escape(scoped) + '$)')
        module = host + '::schedule_store::'
        impl = '_<impl ' + module + 'ScheduleStore>::'
        trait = ('^_<' + module + 'session_host::ManagerScheduleHost as '
                 'desk_agent_data_store::schedule::session::ScheduleHostStores'
                 '<sea_orm::database::transaction::DatabaseTransaction>>::')
        poll = r'::_\{\{closure\}\}$'
        owners.update({
            '::owner_prompt_retention_on': trait + 'owner_prompt_retention' + poll,
            '::record_prompt_retention_on': trait + 'record_prompt_retention' + poll,
            'desk_agent_data_store::schedule::resume_claim::claim_continuation_on':
                '^' + module + 'resume_claim::' + impl + 'claim_continuation_on' + poll,
            'desk_agent_data_store::schedule::resume_admission::agent_retrieval_deadline_on':
                '^' + module + 'resume_admission::' + impl + 'agent_retrieval_deadline_on' + poll,
            '::agent_data_store::accept_input_on':
                '^' + host + '::agent_run_event_store::ManagerRunEventStore::admit_user_input' + poll,
        })
    patterns = ['(?:' + pattern + '|' + owner + ')' if (owner := next((owner for child, owner in owners.items() if child in pattern), None)) else pattern
            for pattern in patterns]
    return [include_v0_impl_paths(pattern, package) for pattern in patterns]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--workspace', type=Path, default=HERE.parents[1])
    parser.add_argument('--package', choices=REQUIRED, required=True)
    parser.add_argument('--bin', action='store_true', help='measure the Manager production binary')
    parser.add_argument('--profile', choices=['debug', 'release'], default='debug')
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    command = [sys.executable, str(HERE / 'check.py'), '--workspace', str(args.workspace),
               '--package', args.package, '--profile', args.profile, '--ceiling', str(report.HARD_FRAME_LIMIT),
               '--output', str(args.output)]
    if args.bin:
        if args.package != 'lcxbox-agent-desk-manager':
            parser.error('--bin selects the Manager production binary')
        command.append('--bin')
    for pattern in required_patterns(args.package, args.profile, args.bin):
        command.extend(['--required', pattern])
    return subprocess.call(command)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
