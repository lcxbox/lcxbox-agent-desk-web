"""Select agent frames instantiated by production host libraries and binary entry points."""
import re


HOSTS = {
    'lcxbox-agent-desk-manager': (
        'lcxbox_agent_desk_manager::service', 'ScheduleExecutor', 'main_request_executor::MainRequestExecutor',
    ),
    'lcxbox-agent-desk-server': (
        'desk_signal', 'SignalScheduleExecutor', 'ai_agent_orchestrator::main_requests::SignalMainRequestExecutor',
    ),
}

# Apply this to demangled physical symbols so the concrete child future identifies
# its actual stream or runtime specialization, even when codegen is downstream.
SCOPED = re.compile(
    r'::worker::agent::file_reference_store::'
    r'|::worker::agent::computer_use_broker::ComputerUseBroker>::'
    r'(?:inspect_(?:excel|word|powerpoint)_batch|publish_(?:excel|word|powerpoint)_copy_with_lease)(?=::|$)'
    r'|::schedule_executor::(?:Signal)?ScheduleExecutor>::'
    r'(?:process_goal\w*|load_goal_context|prepare_goal_turn|dispatch_goal|settle_goal|scan_once|scan_goals(?:_once)?|scan_scheduled_runs|'
    r'drive_subagent\w*|process_mailbox|process_wake|run_subagent\w*|run_approval_reviews|scan_(?:default|permission|command)_reviews|run)(?=::|$)'
    r'|::(?:main_request_executor::MainRequestExecutor|main_requests::SignalMainRequestExecutor)>::run(?:_requests|_adjustments|_replies|_sources)?(?=::|$)'
    r'|desk_agent_data_store::main_request::steering::scan::'
    r'|::(?:agent_)?approval_dispatch::(?:process_pending_permission_review|review_and_settle|finish_permission_review)(?=::|$)'
    r'|::agent_approval_store::(?:claim_permission_review|prepare_permission_review_batch|settle_permission_review|authorize_claim_on|check_settlement_source_on)(?=::|$)'
    r'|::agent_approval_dispatch::PermissionReviewDispatch>::(?:prepare|review_candidates|run_claimed|finalize_batch|deny_goal|deny_directory)(?=::|$)'
    r'|::agent_approval_store::(?:authorize_review_claim_on|reserve_review_claim|current_review_authority_on|settle_review_ledger_on|'
    r'project_review_settlement_on|prepare_candidates_on|restore_candidate_for_batch_on)(?=::|$)'
    r'|::agent_session_store::(?:Signal)?AgentSessionStore(?: as desk_diagnose_core::seam::SessionSeam)?>::(?:claim_turn|claim_existing|claim_new|claim_recovered_orphan)(?=::|$)'
    r'|::agent_run_event_store::(?:ManagerRunEventStore|SignalAgentRunEventStore)>::(?:admit_user_input|claim_user_input)(?=::|$)'
    r'|::agent_loop_driver::scheduled_initial::(?:claim_manager_scheduled_initial|prepare_scheduled_initial|claim_prepared_initial)(?=::|$)'
    r'|::agent_data_store::account_cleanup::(?:purge_on|erase_agent_outputs_on|erase_history_and_memory_on|erase_actor_runtime_on)(?=::|$)'
)


# The scheduler owns this existing Actix task. It now passes a boxed phase
# to JoinSet; this startup specialization can be shared by other callers.
BOXED_LOOP = ('core::pin::Pin<alloc::boxed::Box<dyn core::future::future::Future<Output = '
              'core::result::Result<desk_diagnose_core::agent_loop::LoopOutcome, desk_agent_protocol::AgentError>>>>')


def local_spawn(future):
    return 'tokio::task::local::spawn_local_inner::<' + future + '>::{closure#0}'


def protected(name):
    # Both stream paths now store erased unit futures in FuturesUnordered.
    # These exact shared new/push specializations no longer identify one caller.
    erased = '<futures_util::stream::futures_unordered::FuturesUnordered<core::pin::Pin<alloc::boxed::Box<dyn core::future::future::Future<Output = ()>'
    return (SCOPED.search(name) is not None or name == local_spawn(BOXED_LOOP)
            or 'desk_office_batch::' in name
            or 'lcxbox_agent_desk_server::worker::agent::office_files::' in name
            or 'lcxbox_agent_desk_server::worker::agent::computer_use_broker::xlsx::' in name
            or 'lcxbox_agent_desk_server::worker::agent::computer_use_broker::docx::' in name
            or 'lcxbox_agent_desk_server::worker::agent::computer_use_broker::pptx::' in name
            or 'lcxbox_agent_desk_server::worker::agent::docx_file::' in name
            or 'lcxbox_agent_desk_server::worker::agent::xlsx_file::' in name
            or 'lcxbox_agent_desk_server::worker::agent::file_reference_store::office_publish::' in name
            or (name.startswith(erased) and name.endswith(('::new', '::push'))))


def manager_binary_frame(name):
    return protected(name) or re.search(r'lcxbox_agent_desk_manager::(?:run|serve)::\{closure#0\}', name) is not None


def claim_pattern(package):
    manager = package == 'lcxbox-agent-desk-manager'
    host = 'lcxbox_agent_desk_manager::service' if manager else 'desk_signal'
    store = ('AgentSessionStore' if manager else 'SignalAgentSessionStore')
    return r'^_<' + host + '::agent_session_store::' + store + r' as desk_diagnose_core::seam::SessionSeam>::claim_turn::_\{\{closure\}\}$'


def physical(name):
    return '^physical: ' + re.escape(name) + '$'


def poll(owner, method):
    return '^' + re.escape(owner + '::' + method + '::_{{closure}}') + '$'


def stream_polls(host, scheduler, method, candidate):
    # Match the Stream method on this exact iterator. A drop or a helper whose
    # arguments merely mention the scheduler has different ownership.
    store = ('desk_agent_data_store::subagent_store' if candidate == 'wake::WakeCandidate'
             else host + '::agent_subagent_store')
    row = re.escape(store + '::' + candidate)
    factory = re.escape('<' + host + '::schedule_executor::' + scheduler + '>::' + method)
    factory += r'::\{closure#0\}::\{closure#\d+\}'
    iterator = (r'futures_util::stream::iter::Iter<core::iter::adapters::map::Map<'
                r'alloc::vec::into_iter::IntoIter<' + row + '>, ' + factory + '>>')
    return ['^physical: <futures_util::stream::stream::' + wrapper + '<' + iterator +
            r'> as futures_core::stream::Stream>::poll_next$'
            for wrapper in ('fuse::Fuse', 'buffer_unordered::BufferUnordered')]


def optimized_stream_poll(host, scheduler, method, candidate):
    # Optimized builds inline the stream loops to different depths: the Fuse
    # poll remains, the BufferUnordered poll is inlined into its
    # StreamExt::poll_next_unpin caller, or both are inlined into the poll of
    # the scan's `next()` future. Each remaining symbol is the concrete poll
    # for this row and scheduler.
    fuse, buffered = stream_polls(host, scheduler, method, candidate)
    unpin = buffered.replace(r' as futures_core::stream::Stream>::poll_next$',
                             r' as futures_util::stream::stream::StreamExt>::poll_next_unpin$')
    stream = buffered[len('^physical: <'):-len(r' as futures_core::stream::Stream>::poll_next$')]
    after = r'^physical: <futures_util::stream::stream::next::Next<' + stream
    after += r'> as core::future::future::Future>::poll$'
    return '(?:' + fuse + '|' + unpin + '|' + after + ')'


def approval_store_polls(manager):
    host = 'lcxbox_agent_desk_manager::service' if manager else 'desk_signal'
    return [poll(host + '::agent_approval_store', method) for method in
            ('prepare_permission_review_batch', 'claim_permission_review', 'settle_permission_review')]


def approval_polls(manager):
    dispatch = ('lcxbox_agent_desk_manager::service::agent_approval_dispatch' if manager
                else 'desk_signal::approval_dispatch')
    return [poll(dispatch, 'process_pending_permission_review'), *approval_store_polls(manager)]


def approval_stage_polls(manager):
    if manager:
        host = 'lcxbox_agent_desk_manager::service'
        dispatch = host + '::agent_approval_dispatch::PermissionReviewDispatch'
        methods = ('prepare', 'review_candidates', 'run_claimed', 'finalize_batch', 'deny_goal', 'deny_directory')
        storage = ('authorize_review_claim_on', 'reserve_review_claim', 'current_review_authority_on',
                   'settle_review_ledger_on', 'project_review_settlement_on', 'prepare_candidates_on',
                   'restore_candidate_for_batch_on')
    else:
        host = 'desk_signal'
        dispatch = host + '::approval_dispatch'
        methods = ('review_and_settle', 'finish_permission_review')
        storage = ('authorize_claim_on', 'check_settlement_source_on')
    return [*(poll(dispatch, method) for method in methods),
            *(poll(host + '::agent_approval_store', method) for method in storage)]


def business_polls(package):
    host, scheduler, requests = HOSTS[package]
    owner = host + '::schedule_executor::' + scheduler
    manager = package == 'lcxbox-agent-desk-manager'
    methods = ['scan_once', 'drive_subagent', 'process_mailbox', 'process_wake']
    if manager:
        methods.extend(['process_goal_inner', 'scan_goals_once', 'scan_default_reviews',
                        'scan_permission_reviews', 'scan_command_reviews'])
    else:
        methods.extend(['process_goal', 'scan_scheduled_runs', 'scan_goals'])
    patterns = [poll(owner, method) for method in methods]
    patterns.extend(poll(host + '::' + requests, method) for method in ('run_requests', 'run_adjustments', 'run_replies', 'run_sources'))
    return patterns


# Each subagent scan streams its candidates through one concrete map.
SUBAGENT_STREAMS = [('run_subagent_tasks', 'claim::MailboxCandidate'), ('run_subagent_waits', 'wake::WakeCandidate')]


def debug_dispatch_patterns(package):
    host, scheduler, requests = HOSTS[package]
    concrete = '<' + host + '::schedule_executor::' + scheduler + '>'
    patterns = business_polls(package)
    for method, row in SUBAGENT_STREAMS:
        patterns.extend(stream_polls(host, scheduler, method, row))
    for method in ('run', 'run_subagent_tasks', 'run_subagent_waits', 'run_approval_reviews'):
        patterns.append(physical(local_spawn(concrete + '::' + method + '::{closure#0}')))
    patterns.append(physical(local_spawn('<' + host + '::' + requests + '>::run::{closure#0}')))
    if package == 'lcxbox-agent-desk-server':
        patterns.append(physical(local_spawn(BOXED_LOOP)))
    return patterns


def required_patterns(package, profile):
    if package == 'lcxbox-agent-desk-manager' and profile == 'debug':
        # The unoptimized binary drives serve; scheduler code is in its library.
        return [poll('lcxbox_agent_desk_manager', method) for method in ('run', 'serve')]
    if package == 'lcxbox-agent-desk-server' and profile == 'debug':
        return debug_dispatch_patterns(package)
    host, scheduler, requests = HOSTS[package]
    patterns = []
    owner = host + '::schedule_executor::' + scheduler
    entries = [(owner, method) for method in ('run', 'run_subagent_tasks', 'run_subagent_waits',
                                              'run_approval_reviews')]
    entries.append((host + '::' + requests, 'run'))
    for entry, method in entries:
        future = '<' + entry + '>::' + method + '::{closure#0}'
        instrumented = '<tracing::instrument::Instrumented<' + future + '> as core::future::future::Future>::poll'
        patterns.append('(?:' + poll(entry, method) + '|' + physical(instrumented) + ')')
    if package == 'lcxbox-agent-desk-server':
        patterns.extend(business_polls(package))
        # The optimized boxed dispatch is driven here; its three storage
        # phases have their own emitted polls in the signal library.
        dispatch = 'desk_signal::approval_dispatch::process_pending_permission_review::{closure#0}'
        pinned = '<core::pin::Pin<alloc::boxed::Box<' + dispatch + '>> as core::future::future::Future>::poll'
        patterns.append('(?:' + poll('desk_signal::approval_dispatch', 'process_pending_permission_review') +
                        '|' + physical(pinned) + ')')
    for method, row in SUBAGENT_STREAMS:
        patterns.append(optimized_stream_poll(host, scheduler, method, row))
    return patterns
