import json
import re
import unittest
import tempfile
from pathlib import Path
from unittest import mock
import contextlib
import io
import check as stack_check
import report
import run as gate
import consumer
import symbols
import subprocess


def record(size, symbol='_ZN18desk_diagnose_core10agent_loop14run_inner_impl17h0123456789abcdefE'):
    return json.dumps({'message': {'message': f"{size} stack bytes in function '{symbol}'"}})


class Reports(unittest.TestCase):
    def test_adjustment_scanners_require_the_host_poll(self):
        for package, (host, _, requests) in consumer.HOSTS.items():
            owner = host + '::' + requests
            frame = '<' + owner + '>::run_adjustments::{closure#0}'
            self.assertTrue(consumer.protected(frame))
            execute = symbols.execution_name(frame)
            for profile in ('debug', 'release'):
                patterns = [p for p in gate.required_patterns(package, profile) if 'run_adjustments' in p]
                self.assertEqual(len(patterns), 1)
                self.assertRegex(execute, patterns[0])
                self.assertNotRegex(execute.replace('run_adjustments', 'run_requests'), patterns[0])
                self.assertNotRegex(execute + '::_{{closure}}', patterns[0])
            data = {'frames': {frame: report.HARD_FRAME_LIMIT + 1}, 'execution_names': [execute]}
            self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))
        shared = 'desk_agent_data_store::main_request::steering::scan::run::<host>::{closure#0}'
        self.assertTrue(consumer.protected(shared))

    def test_file_handles_require_executing_core_host_and_worker_frames(self):
        core = 'desk_diagnose_core::'
        server = 'lcxbox_agent_desk_server::worker::agent::file_reference_store::'
        manager_save = '<lcxbox_agent_desk_manager::service::agent_session_store::AgentSessionStore as ' + core + 'seam::SessionSeam>::save'
        host_save = '<desk_signal::agent_session_store::SignalAgentSessionStore as ' + core + 'seam::SessionSeam>::save'
        for package, scope, name in [
                ('desk-diagnose-core', report.protected, core + 'file_handles::file'),
                ('desk-diagnose-core', report.protected, core + 'file_handles::remember_call'),
                ('desk-diagnose-core', report.protected, core + 'file_model_input::expand_handles'),
                ('desk-diagnose-core', report.protected, core + 'ui_references::UiReferenceState::observe_file_history_with_archive'),
                ('desk-diagnose-core', report.protected, core + 'request_devices::infer_single_target'),
                ('desk-diagnose-core', report.protected, core + 'model_input::describe_error_with_schema'),
                ('desk-signal', report.protected, host_save + '::{closure#0}'),
                ('desk-signal', report.protected, host_save + '_response::{closure#0}'),
                ('desk-signal', report.protected, '<desk_signal::agent_session_store::SignalAgentSessionStore>::save_response_with_event' + '::{closure#0}' * 3),
                ('lcxbox-agent-desk-manager', report.protected, manager_save + '::{closure#0}'),
                ('lcxbox-agent-desk-manager', report.protected, manager_save + '_response' + '::{closure#0}'),
                ('lcxbox-agent-desk-server', consumer.protected, server + 'resolve_directory_target')]:
            with self.subTest(package=package, name=name):
                self.assertTrue(scope(name))
                execute = symbols.execution_name(name)
                data = {'frames': {name: 64}, 'execution_names': [execute]}
                for profile in ('debug', 'release'):
                    required = [p for p in gate.required_patterns(package, profile) if re.search(p, execute)]
                    self.assertTrue(required)
                    self.assertFalse(report.check_ceiling(data, report.HARD_FRAME_LIMIT, required))
                    drop = 'core::ptr::drop_in_place::<' + name + '>'
                    only_drop = {'frames': {drop: 64}, 'execution_names': []}
                    self.assertTrue(report.check_ceiling(only_drop, report.HARD_FRAME_LIMIT, required))
                data['frames'][name] = report.HARD_FRAME_LIMIT + 1
                self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))

    def test_office_broker_methods_are_protected_as_concrete_impls(self):
        required = [p for p in gate.required_patterns('lcxbox-agent-desk-server', 'debug')
                    if 'ComputerUseBroker' in p]
        self.assertEqual(len(required), 6)
        broker = '<lcxbox_agent_desk_server::worker::agent::computer_use_broker::ComputerUseBroker>::'
        frames = {broker + method: 512 for app in ('word', 'excel', 'powerpoint')
                  for method in (f'inspect_{app}_batch', f'publish_{app}_copy_with_lease')}
        self.assertTrue(all(consumer.protected(name) for name in frames))
        names = [symbols.execution_name(frame) for frame in frames]
        data = {'frames': frames, 'execution_names': names}
        self.assertFalse(report.check_ceiling(data, report.HARD_FRAME_LIMIT, required))
        for method in names:
            data['execution_names'] = [name for name in names if name != method] + [method + '::_{{closure}}']
            self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, required))

    def test_worker_version_check_requires_the_platform_body(self):
        package = 'lcxbox-agent-desk-server'
        prefix = 'lcxbox_agent_desk_server::worker::agent::file_reference_store::text_mutation::'
        for platform, body in [('win32', 'mutate'), ('darwin', 'mutate_with_hooks'), ('linux', 'mutate_with_submit')]:
            with mock.patch.object(gate.sys, 'platform', platform):
                for profile in ('debug', 'release'):
                    required = [p for p in gate.required_patterns(package, profile) if 'text_mutation' in p]
                    self.assertEqual(len(required), 1)
                    for candidate in ['mutate', 'mutate_with_hooks', 'mutate_with_submit']:
                        name = prefix + candidate
                        self.assertTrue(consumer.protected(name))
                        data = {'frames': {name: 64}, 'execution_names': [name]}
                        self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, required),
                                         candidate == body or (profile == 'release' and candidate == 'mutate'))

    def test_optimized_handle_expansion_requires_its_direct_owner(self):
        core = 'desk_diagnose_core::'
        name = core + 'ui_model_ids::resolve_device_input'
        for profile in ('debug', 'release'):
            required = [p for p in gate.required_patterns('desk-diagnose-core', profile)
                        if 'file_model_input::expand_handles' in p]
            self.assertEqual(len(required), 1)
            for candidate in [name, name + '::{closure#0}', core + 'ui_model_ids::resolve_session_call_with_context']:
                data = {'frames': {candidate: 128}, 'execution_names': [symbols.execution_name(candidate)]}
                self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, required),
                                 profile == 'release' and candidate == name)

    def test_manager_browser_turn_requires_its_executing_poll(self):
        owner = 'lcxbox_agent_desk_manager::service::ai_agent::run_browser_ai_agent'
        pattern = consumer.poll('lcxbox_agent_desk_manager::service::ai_agent', 'run_browser_ai_agent')
        for profile in ('debug', 'release'):
            self.assertIn(pattern, gate.required_patterns('lcxbox-agent-desk-manager', profile))
        poll = owner + '::{closure#0}'
        self.assertTrue(report.protected(poll))
        for name in [owner, 'core::ptr::drop_in_place::<' + poll + '>', poll]:
            key = symbols.execution_name(name)
            data = {'frames': {name: 64}, 'execution_names': [key] if key else []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, [pattern]), name == poll)
        oversized = {'frames': {poll: 132560}, 'execution_names': [symbols.execution_name(poll)]}
        self.assertTrue(report.check_ceiling(oversized, report.HARD_FRAME_LIMIT, [pattern]))

    def test_consumer_tracks_the_actual_claim_poll_and_limits_wrapper_frames(self):
        raw = ('_RNCNvXsg_NtNtCsfaSKKrRj4oS_25lcxbox_agent_desk_manager7service19agent_session_store'
               'NtB7_17AgentSessionStoreNtNtCs19gHUVhkbna_18desk_diagnose_core4seam11SessionSeam10claim_turn0Bb_')
        data = report.collect_records([(299040, raw)], scope=consumer.protected)
        required = [consumer.claim_pattern('lcxbox-agent-desk-manager')]
        self.assertEqual(len(report.check_ceiling(data, report.HARD_FRAME_LIMIT, required)), 1)
        self.assertIn('299040 > 131072', report.check_ceiling(data, report.HARD_FRAME_LIMIT, required)[0])
        name = next(iter(data['frames']))
        for other in [name.removesuffix('::{closure#0}'), 'core::ptr::drop_glue::<' + name + '>']:
            self.assertTrue(consumer.protected(other))
            key = symbols.execution_name(other)
            self.assertTrue(report.check_ceiling({'frames': {other: 32}, 'execution_names': [key] if key else []},
                                                report.HARD_FRAME_LIMIT, required))

    def test_stream_poll_requires_matching_method_iterator_row_and_task_owner(self):
        host, scheduler, _ = consumer.HOSTS['lcxbox-agent-desk-server']
        patterns = consumer.stream_polls(host, scheduler, 'run_subagent_tasks', 'claim::MailboxCandidate')
        future = '<desk_signal::schedule_executor::SignalScheduleExecutor>::run_subagent_tasks::{closure#0}::{closure#3}'
        iterator = ('futures_util::stream::iter::Iter<core::iter::adapters::map::Map<alloc::vec::into_iter::IntoIter<'
                    'desk_signal::agent_subagent_store::claim::MailboxCandidate>, ' + future + '>>')
        fuse = '<futures_util::stream::stream::fuse::Fuse<' + iterator + '> as futures_core::stream::Stream>::poll_next'
        buffered = fuse.replace('fuse::Fuse', 'buffer_unordered::BufferUnordered')
        frames = {fuse: 237056, buffered: 142272}
        self.assertTrue(all(consumer.protected(name) for name in frames))
        errors = report.check_ceiling({'frames': frames, 'execution_names': []}, report.HARD_FRAME_LIMIT, patterns)
        self.assertEqual(len(errors), 2)
        self.assertTrue(all('> 131072' in error for error in errors))
        for wrong in [fuse.replace('run_subagent_tasks', 'run_subagent_waits'), fuse.replace('claim::MailboxCandidate', 'wake::WakeCandidate'),
                      fuse.replace('::poll_next', '::size_hint'), 'core::ptr::drop_glue::<' + fuse + '>']:
            self.assertTrue(report.check_ceiling({'frames': {wrong: 32, buffered: 32}, 'execution_names': []},
                                                report.HARD_FRAME_LIMIT, patterns))

    def test_optimized_stream_poll_accepts_either_remaining_concrete_poll(self):
        host, scheduler, _ = consumer.HOSTS['lcxbox-agent-desk-manager']
        pattern = consumer.optimized_stream_poll(host, scheduler, 'run_subagent_waits', 'wake::WakeCandidate')
        future = ('<lcxbox_agent_desk_manager::service::schedule_executor::ScheduleExecutor>'
                  '::run_subagent_waits::{closure#0}::{closure#0}')
        iterator = ('futures_util::stream::iter::Iter<core::iter::adapters::map::Map<alloc::vec::into_iter::IntoIter<'
                    'desk_agent_data_store::subagent_store::wake::WakeCandidate>, ' + future + '>>')
        fuse = '<futures_util::stream::stream::fuse::Fuse<' + iterator + '> as futures_core::stream::Stream>::poll_next'
        unpin = ('<futures_util::stream::stream::buffer_unordered::BufferUnordered<' + iterator +
                 '> as futures_util::stream::stream::StreamExt>::poll_next_unpin')
        buffered = 'futures_util::stream::stream::buffer_unordered::BufferUnordered<' + iterator + '>'
        after = ('<futures_util::stream::stream::next::Next<' + buffered +
                 '> as core::future::future::Future>::poll')
        for name in (fuse, unpin, after):
            self.assertTrue(consumer.protected(name))
            self.assertEqual(report.check_ceiling({'frames': {name: 144}, 'execution_names': []},
                                                  report.HARD_FRAME_LIMIT, [pattern]), [])
        for wrong in (unpin.replace('desk_agent_data_store::subagent_store',
                                     'lcxbox_agent_desk_manager::service::agent_subagent_store'),
                      unpin.replace('wake::WakeCandidate', 'claim::MailboxCandidate'),
                      unpin.replace('run_subagent_waits', 'run_subagent_tasks'),
                      'core::ptr::drop_glue::<' + unpin + '>',
                      after.replace('wake::WakeCandidate', 'claim::MailboxCandidate'),
                      '<futures_util::stream::stream::next::Next<' + buffered + '>>::new',
                      'core::ptr::drop_glue::<futures_util::stream::stream::next::Next<' + buffered + '>>'):
            self.assertTrue(report.check_ceiling({'frames': {wrong: 32}, 'execution_names': []},
                                                report.HARD_FRAME_LIMIT, [pattern]))

    def test_consumer_spawn_measurement_is_the_actual_start_function(self):
        scheduler = '<desk_signal::schedule_executor::SignalScheduleExecutor>::run::{closure#0}'
        spawn = 'tokio::task::local::spawn_local_inner::<' + scheduler + '>::{closure#0}'
        patterns = [p for p in consumer.debug_dispatch_patterns('lcxbox-agent-desk-server')
                    if p == consumer.physical(spawn)]
        self.assertEqual(len(patterns), 1)
        for frame in (spawn, 'core::ptr::drop_glue::<' + spawn + '>', scheduler,
                      spawn.replace('spawn_local_inner', 'unrelated'), spawn.replace('::run::', '::run_subagent_tasks::')):
            errors = report.check_ceiling({'frames': {frame: 32}, 'execution_names': []}, report.HARD_FRAME_LIMIT, patterns)
            self.assertEqual(not errors, frame == spawn)

    def test_consumer_release_requires_the_real_instrumented_executor_poll(self):
        owner = 'desk_signal::schedule_executor::SignalScheduleExecutor'
        body = '<' + owner + '>::run::{closure#0}'
        annotated = '<tracing::instrument::Instrumented<' + body + '> as core::future::future::Future>::poll'
        pats = [p for p in consumer.required_patterns('lcxbox-agent-desk-server', 'release') if consumer.physical(annotated) in p]
        self.assertEqual(len(pats), 1)
        for name in (annotated, body, annotated.replace('::poll', '::drop'), annotated.replace('::run::', '::scan_once::'),
                     'core::ptr::drop_glue::<' + annotated + '>'):
            key = symbols.execution_name(name)
            data = {'frames': {name: 32}, 'execution_names': [key] if key else []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, pats), name in (annotated, body))

    def test_permission_review_fails_on_the_original_host_frames_and_on_drop_only(self):
        for manager, host, module, sizes in [
                (False, 'desk_signal', 'approval_dispatch', (339952, 124432, 163904, 254688)),
                (True, 'lcxbox_agent_desk_manager::service', 'agent_approval_dispatch', (365328, 193536, 231392, 293424))]:
            frames = {host + '::' + module + '::process_pending_permission_review::{closure#0}': sizes[0],
                      host + '::agent_approval_store::prepare_permission_review_batch::{closure#0}': sizes[1],
                      host + '::agent_approval_store::claim_permission_review::{closure#0}': sizes[2],
                      host + '::agent_approval_store::settle_permission_review::{closure#0}': sizes[3]}
            self.assertTrue(all(consumer.protected(name) for name in frames))
            required = consumer.approval_polls(manager)
            data = {'frames': frames, 'execution_names': [symbols.execution_name(name) for name in frames]}
            errors = report.check_ceiling(data, report.HARD_FRAME_LIMIT, required)
            self.assertEqual(len(errors), sum(size > report.HARD_FRAME_LIMIT for size in sizes))
            self.assertTrue(all(' > 131072:' in error for error in errors))
            drops = {'core::ptr::drop_glue::<' + name + '>': 64 for name in frames}
            errors = report.check_ceiling({'frames': drops, 'execution_names': []}, report.HARD_FRAME_LIMIT, required)
            self.assertEqual(len(errors), len(required))
            self.assertTrue(all('missing required' in error for error in errors))

    def test_optimized_oss_permission_dispatch_requires_its_concrete_pinned_poll(self):
        body = 'desk_signal::approval_dispatch::process_pending_permission_review::{closure#0}'
        pinned = '<core::pin::Pin<alloc::boxed::Box<' + body + '>> as core::future::future::Future>::poll'
        required = [p for p in gate.required_patterns('lcxbox-agent-desk-server', 'release')
                    if 'process_pending_permission_review' in p]
        self.assertEqual(len(required), 1)
        for name in [body, pinned, pinned.replace('::poll', '::drop'), 'core::ptr::drop_glue::<' + pinned + '>']:
            key = symbols.execution_name(name)
            data = {'frames': {name: 3296}, 'execution_names': [key] if key else []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, required), name in [body, pinned])
        self.assertTrue(all(p in gate.required_patterns('desk-signal', 'release')
                            for p in consumer.approval_store_polls(False)))

    def test_manager_drain_requires_the_permission_dispatch_it_actually_polls(self):
        host = 'lcxbox_agent_desk_manager::service'
        dispatch = host + '::agent_approval_dispatch::process_pending_permission_review::{closure#0}'
        admitted = '<' + host + '::manager_drain::ManagerDrain>::admitted<' + dispatch + '>::{closure#0}'
        pinned = '<core::pin::Pin<alloc::boxed::Box<' + admitted + '>> as core::future::future::Future>::poll'
        required = [p for p in gate.required_patterns('lcxbox-agent-desk-manager', 'release')
                    if 'process_pending_permission_review' in p]
        self.assertEqual(len(required), 1)
        for name in [pinned, pinned.replace('admitted<', 'new<'), pinned.replace('::{closure#0}>', '::{closure#1}>'),
                     'core::ptr::drop_glue::<' + pinned + '>']:
            data = {'frames': {name: 64}, 'execution_names': []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, required), name == pinned)

    def test_claim_and_schedule_storage_require_the_actual_first_poll(self):
        for package, host, store in [('desk-signal', 'desk_signal', 'SignalAgentSessionStore'),
                                     ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service', 'AgentSessionStore')]:
            methods = [('<' + host + '::agent_session_store::' + store + '>::', method)
                       for method in ('claim_existing', 'claim_new')]
            methods.extend([('desk_agent_data_store::schedule::create::', 'create_task_on'),
                            ('desk_agent_data_store::schedule::proposal::', 'manage_on')])
            for base, method in methods:
                name = base + method + '::{closure#0}'
                required = [p for p in gate.required_patterns(package, 'release') if method + '::' in p]
                self.assertEqual(len(required), 1)
                for other in [name, base + method, 'core::ptr::drop_glue::<' + name + '>',
                              name + '::{closure#1}']:
                    key = symbols.execution_name(other)
                    data = {'frames': {other: 16}, 'execution_names': [key] if key else []}
                    self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, required), other == name)

    def test_external_core_uses_the_host_lockfile_and_verifies_resolved_features(self):
        host_features = ['default', 'content-safety-eval']
        member = {'id': 'core-id', 'name': 'desk-diagnose-core'}
        core = {'resolved_features': list(reversed(host_features)), 'frames': {stack_check.FRESH_TASK_POLL: 2048}}
        for is_member in [True, False]:
            meta = {'workspace_members': ['core-id'] if is_member else ['manager-id'],
                    'packages': [member] if is_member else [{'id': 'manager-id', 'name': 'manager'}]}
            with mock.patch.object(stack_check.subprocess, 'check_output', return_value=json.dumps(meta)), \
                    mock.patch.object(stack_check, 'collect_package', return_value=core) as measured:
                self.assertEqual(stack_check.measure_external_core(Path('host'), 'release', 'a-target', host_features), core)
                measured.assert_called_once_with(Path('host'), 'desk-diagnose-core', 'release', 'a-target',
                                                 ','.join(host_features) if is_member else '', is_member)
                for wrong in [dict(core, resolved_features=['default']), dict(core, frames={})]:
                    measured.return_value = wrong
                    with self.assertRaisesRegex(ValueError, 'external fresh-task poll'):
                        stack_check.measure_external_core(Path('host'), 'release', 'a-target', host_features)

    def test_interrupted_cargo_build_is_distinguished_from_a_missing_frame_record(self):
        with mock.patch.object(stack_check.subprocess, 'Popen') as popen:
            process = popen.return_value.__enter__.return_value
            for status, finished, message in [(-15, False, 'did not finish'), (0, True, 'no protected stack frames')]:
                process.stdout = iter([json.dumps({'reason': 'build-finished', 'success': finished})])
                process.wait.return_value = status
                with self.assertRaisesRegex(ValueError, message):
                    stack_check.collect_package(Path('.'), 'desk-signal', 'debug', None, '', False)

    def test_installed_compiler_reads_the_large_and_small_probe_frames(self):
        stack_check.known_overflow_probe()
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory, 'small.rs')
            source.write_text('fn main() { std::hint::black_box(&[0u8; 64]); }')
            result = subprocess.run(
                ['rustc', str(source), '--crate-name', 'agent_stack_probe', '--emit=obj',
                 '-o', str(source.with_suffix('.o')), '-C', 'opt-level=0',
                 '-C', 'remark=prolog-epilog', '--error-format=json'],
                check=True, capture_output=True, text=True)
            data = report.collect(result.stderr.splitlines())
            self.assertGreater(data['frames']['agent_stack_probe::main'], 0)
            self.assertEqual(report.check_ceiling(data, report.HARD_FRAME_LIMIT,
                                                 ['^agent_stack_probe::main$']), [])

    def test_v0_coverage_requires_the_owner_and_actual_poll(self):
        name = 'desk_signal::agent_data_store::memory_write::write'
        poll = name + '::{closure#0}'
        pattern = '^' + name + r'::_\{\{closure\}\}$'
        for full_name, matches in [(name, False), (poll, True),
                                   (name + '::<u32>::{closure#1}', True),
                                   ('desk_signal::agent_data_store::wrap::<' + poll + '>', False),
                                   ('core::ptr::drop_in_place::<' + poll + '>', False)]:
            with self.subTest(full_name=full_name):
                execution = symbols.execution_name(full_name)
                data = {'frames': {full_name: 48}, 'execution_names': [execution] if execution else []}
                self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, [pattern]), matches)
                data['frames'][full_name] = report.HARD_FRAME_LIMIT + 1
                self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))

    def test_v0_method_names_inside_receiver_arguments_and_future_shims_do_not_count(self):
        callee = 'desk_signal::ai_agent_orchestrator::prepare_composed_turn'
        receiver = '<desk_diagnose_core::stream::StreamingTurnSink<' + callee + '::{closure#0}> as desk_diagnose_core::seam::TurnSink>::send'
        shim = '<' + callee + '::{closure#0} as core::future::into_future::IntoFuture>::into_future'
        for name in (receiver, shim):
            execution = symbols.execution_name(name)
            data = {'frames': {name: 4096}, 'execution_names': [execution] if execution else []}
            self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, ['ai_agent_orchestrator::prepare_composed_turn']))

    def test_v0_execution_names_follow_operation_relocations(self):
        name = 'desk_diagnose_core::tool_result::project'
        data = report.retain_operation_identity({'frames': {name: 64}, 'execution_names': [name]}, 'desk-diagnose-core')
        expected = '^desk_diagnose_core::ai_agent::data_control::history_restricted::project$'
        self.assertEqual(report.check_ceiling(data, report.HARD_FRAME_LIMIT, [expected]), [])

    def test_release_handled_outcome_requires_the_exact_executor(self):
        future = '<desk_signal::agent_run_event_store::SignalAgentRunEventStore>::handled_outcome::{closure#0}'
        poll = '<core::pin::Pin<alloc::boxed::Box<' + future + '>> as core::future::future::Future>::poll'
        patterns = [p for p in gate.required_patterns('desk-signal', 'release') if '::handled_outcome::' in p]
        self.assertEqual(len(patterns), 1)
        for physical in (poll, poll.replace('closure#0', 'closure#1'), 'desk_diagnose_core::future::boxed::<' + future + '>'):
            data = {'frames': {physical: 2416}, 'execution_names': []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, patterns), physical == poll)

    def test_manager_release_inlined_polls_require_the_exact_owner(self):
        for method, owner in [
                ('read_user_input_state', 'lcxbox_agent_desk_manager::service::agent_loop_driver::input::drive'),
                ('resume_claimed_fresh_task_turn', 'desk_diagnose_core::agent_loop::fresh_task::resume_claimed_fresh_task_turn')]:
            patterns = [p for p in gate.required_patterns('lcxbox-agent-desk-manager', 'release') if method in p]
            self.assertEqual(len(patterns), 1)
            future = owner + '::{closure#0}'
            poll = '<core::pin::Pin<alloc::boxed::Box<' + future + '>> as core::future::future::Future>::poll'
            for physical in [poll, poll.replace('closure#0', 'closure#1'), 'core::ptr::drop_glue::<' + future + '>']:
                data = {'frames': {physical: 4096}, 'execution_names': []}
                self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, patterns), physical == poll)

    def test_steering_requires_the_drive_poll_in_the_revision_scope(self):
        poll = ('<tokio::task::task_local::TaskLocalFuture<'
                'desk_agent_data_store::main_request::steering::Revision, '
                'lcxbox_agent_desk_manager::service::agent_loop_driver::input::drive::{closure#0}>'
                ' as core::future::future::Future>::poll')
        patterns = [p for p in gate.required_patterns('lcxbox-agent-desk-manager', 'release')
                    if 'read_user_input_state' in p]
        self.assertEqual(len(patterns), 1)
        for name in (poll, poll.replace('Revision', 'Other'), poll.replace('drive', 'other'),
                     poll.replace('closure#0', 'closure#1'), 'core::ptr::drop_in_place<' + poll + '>'):
            data = {'frames': {name: 5664}, 'execution_names': []}
            self.assertEqual(not report.check_ceiling(data, report.HARD_FRAME_LIMIT, patterns), name == poll)
        data = {'frames': {poll: report.HARD_FRAME_LIMIT + 1}, 'execution_names': []}
        self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, patterns))

    def test_preparation_needs_the_actual_poll(self):
        for package, name in (
            ('desk-diagnose-core', 'desk_diagnose_core::agent_loop::phases::prepare_iteration_inner'),
            ('desk-signal', 'desk_signal::ai_agent_orchestrator::prepare_composed_turn'),
            ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::agent_loop_driver::prepare_composed_turn'),
        ):
            poll = name + '::_{{closure}}'
            for profile in ('debug', 'release'):
                patterns = [p for p in gate.required_patterns(package, profile) if p.startswith('^' + name + '::')]
                self.assertEqual(len(patterns), 1)
                self.assertEqual(report.check_ceiling({'frames': {poll: 128}}, report.HARD_FRAME_LIMIT, patterns), [])
                for wrong in (name, 'core::ptr::drop_in_place::<' + poll + '>', name.rsplit('::', 1)[0] + '::prepare_iteration::_{{closure}}'):
                    self.assertTrue(report.check_ceiling({'frames': {wrong: 128}}, report.HARD_FRAME_LIMIT, patterns))

    def test_lease_renewal_requires_the_real_shared_poll(self):
        constructor = 'desk_signal_facade::service::lease_heartbeat::renew_until_lost'
        poll = constructor + '::_{{closure}}::_{{closure}}'
        self.assertTrue(report.protected(poll))
        for package in ('desk-signal', 'lcxbox-agent-desk-manager'):
            for profile in ('debug', 'release'):
                patterns = [value for value in gate.required_patterns(package, profile) if 'lease_heartbeat' in value]
                self.assertEqual(len(patterns), 1)
                self.assertEqual(report.check_ceiling({'frames': {poll: 2048}}, report.HARD_FRAME_LIMIT, patterns), [])
                self.assertTrue(report.check_ceiling({'frames': {constructor: 2048}}, report.HARD_FRAME_LIMIT, patterns))
                self.assertTrue(report.check_ceiling({'frames': {poll: report.HARD_FRAME_LIMIT + 1}}, report.HARD_FRAME_LIMIT, patterns))

    def test_encoded_heartbeat_poll_is_collected_before_symbol_normalization(self):
        parts = ['desk_signal_facade', 'service', 'lease_heartbeat', 'renew_until_lost',
                 '_{{closure}}', '_{{closure}}', 'h0123456789abcdef']
        encoded = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
        data = report.collect([record(report.HARD_FRAME_LIMIT + 1, encoded)])
        poll = 'desk_signal_facade::service::lease_heartbeat::renew_until_lost::_{{closure}}::_{{closure}}'
        self.assertEqual(data['frames'][poll], report.HARD_FRAME_LIMIT + 1)
        self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))

    def test_manifest_admission_requires_the_executing_host_trait_future(self):
        for package, store in [
                ('desk-signal', 'desk_signal::agent_session_store::SignalAgentSessionStore'),
                ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::agent_session_store::AgentSessionStore')]:
            constructor = '_<' + store + ' as desk_diagnose_core::seam::SessionSeam>::agent_data_request_manifest'
            poll = constructor + '::_{{closure}}'
            parts = store.split('::') + ['agent_data_request_manifest', 'h0123456789abcdef']
            encoded = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
            data = report.collect([record(report.HARD_FRAME_LIMIT + 1, encoded)])
            self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))
            for profile in ['debug', 'release']:
                patterns = [pattern for pattern in gate.required_patterns(package, profile)
                            if 'agent_data_request_manifest' in pattern]
                self.assertEqual(len(patterns), 1)
                self.assertEqual(report.check_ceiling({'frames': {poll: 2048}}, report.HARD_FRAME_LIMIT, patterns), [])
                for wrong in [constructor, 'core::ptr::drop_in_place<' + poll + '>']:
                    self.assertTrue(report.check_ceiling({'frames': {wrong: 2048}}, report.HARD_FRAME_LIMIT, patterns))

    def test_recorded_call_restoration_and_receipt_verifiers_keep_the_frame_ceiling(self):
        symbols = [
            'desk_diagnose_core::ui_model_ids::resolve_recorded_call',
            'desk_diagnose_core::schedule::run_approval::request_for_original_call',
        ]
        for symbol in symbols:
            with self.subTest(symbol=symbol):
                parts = symbol.split('::') + ['h0123456789abcdef']
                encoded = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
                data = report.collect([record(report.HARD_FRAME_LIMIT + 1, encoded)])
                self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))
        pattern = '^desk_diagnose_core::ui_model_ids::resolve_recorded_call$'
        self.assertIn(pattern, gate.REQUIRED['desk-diagnose-core'])
        self.assertTrue(report.check_ceiling({'frames': {}}, report.HARD_FRAME_LIMIT, [pattern]))

    def test_parameter_validation_execution_frames_are_protected(self):
        for parts in [
            ['desk_agent_protocol','ai_agent','memory','validate_draft_limits','h0123456789abcdef'],
            ['desk_diagnose_core','model_input','check_at','h0123456789abcdef'],
        ]:
            with self.subTest(parts=parts):
                symbol='_ZN'+''.join(str(len(part))+part for part in parts)+'E'
                data=report.collect([record(report.HARD_FRAME_LIMIT+1,symbol)])
                self.assertTrue(report.check_ceiling(data,report.HARD_FRAME_LIMIT,[]))
        required=gate.required_patterns('desk-agent-protocol','debug')
        self.assertTrue(report.check_ceiling({'frames':{}},report.HARD_FRAME_LIMIT,required))

    def test_parameter_guidance_frames_are_protected_by_the_fixed_ceiling(self):
        parts = ['desk_diagnose_core', 'model_constraints', 'add_byte_budgets', 'h0123456789abcdef']
        symbol = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
        self.assertTrue(report.protected('desk_diagnose_core::model_constraints::add_byte_budgets'))
        data = report.collect([record(report.HARD_FRAME_LIMIT + 1, symbol)])
        self.assertTrue(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []))

    def test_tool_output_views_require_real_execution_and_the_fixed_frame_ceiling(self):
        symbols = [
            'desk_diagnose_core::ui_model_ids::project_request',
            'desk_diagnose_core::ui_references::UiReferenceState::resolve_conversation_request',
            'desk_diagnose_core::ui_model_ids::project_tool_message',
        ]
        patterns = [pattern for pattern in gate.REQUIRED['desk-diagnose-core']
                    if any(re.search(pattern, symbol) for symbol in symbols)]
        frames = {symbol: 4096 for symbol in symbols}
        self.assertEqual(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, patterns), [])
        for symbol in symbols:
            self.assertTrue(report.protected(symbol))
            missing = {name: size for name, size in frames.items() if name != symbol}
            self.assertTrue(report.check_ceiling({'frames': missing}, report.HARD_FRAME_LIMIT, patterns))
            wrong = {name: size for name, size in frames.items() if name != symbol}
            wrong['core::ptr::drop_in_place::' + symbol] = 32
            self.assertTrue(report.check_ceiling({'frames': wrong}, report.HARD_FRAME_LIMIT, patterns))
        frames[symbols[0]] = report.HARD_FRAME_LIMIT + 1
        self.assertTrue(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, patterns))

    def test_schedule_argument_receipts_require_execution_and_keep_fixed_limits(self):
        symbols = [
            ('desk-diagnose-core', 'desk_diagnose_core::provider_preflight::read::output_digest'),
            ('desk-diagnose-core', 'desk_diagnose_core::provider_preflight::read::error_output_digest'),
            ('desk-diagnose-core', 'desk_diagnose_core::agent_loop::task_permission::pause::_{{closure}}'),
            ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::capability_grant_store::read_use::impl::read_use::_{{closure}}'),
        ]
        for package, symbol in symbols:
            patterns = [p for p in gate.required_patterns(package, 'debug') if re.search(p, symbol)]
            self.assertTrue(report.protected(symbol))
            parts = symbol.split('::')
            mangled = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
            self.assertEqual(report.collect([record(4096, mangled)])['frames'], {symbol: 4096})
            self.assertTrue(patterns)
            self.assertEqual(report.check_ceiling({'frames': {symbol: 4096}}, report.HARD_FRAME_LIMIT, patterns), [])
            self.assertTrue(report.check_ceiling({'frames': {symbol: report.HARD_FRAME_LIMIT + 1}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place::' + symbol: 32}}, report.HARD_FRAME_LIMIT, patterns))
        self.assertTrue(report.protected('lcxbox_agent_desk_manager::service::remote_tool_routing::read_grants::output_digest'))

    def test_external_poll_is_undefined_in_the_entire_archive(self):
        poll = '__RNCNvNtNtCsbKEYX2Woo77_18desk_diagnose_core10agent_loop10fresh_task30resume_claimed_fresh_task_turn0B7_'
        ctor = '__RNvNtNtCsbKEYX2Woo77_18desk_diagnose_core10agent_loop10fresh_task30resume_claimed_fresh_task_turn'
        self.assertTrue(stack_check.has_external_fresh_task_poll([poll + ' U 0 0']))
        self.assertFalse(stack_check.has_external_fresh_task_poll([ctor + ' U 0 0']))
        self.assertFalse(stack_check.has_external_fresh_task_poll([poll + ' U 0 0', poll + ' T 40 20']))

    def test_v0_release_alias_requires_the_same_physical_location(self):
        target = '_RNvNtNtCs5qpaZT4w7cE_18desk_diagnose_core8schedule8proposal13invalid_input'
        measured = '_RNvNtCs5qpaZT4w7cE_18desk_diagnose_core23conversation_attachment7invalid'
        sizes = {}
        report.collect([record(80, measured), record(32)], sizes)
        self.assertEqual(sizes, {measured.lstrip('_'): 80})
        for file_format, section in [('elf64-x86-64', '.text.functions'), ('mach-o arm64', '__TEXT,__text')]:
            table = [f'first.o: file format {file_format}', f'0010 g F {section} _{target}']
            alias = f'0010 g F {section} _{measured}'
            suffixed = [table[0], table[1] + '.llvm.12345', alias]
            self.assertEqual(stack_check.schedule_error_frame(suffixed, sizes), (80, '_' + measured))
            self.assertEqual(stack_check.schedule_error_frame(table + [alias], sizes), (80, '_' + measured))
            self.assertIsNone(stack_check.schedule_error_frame(table + [alias.replace('0010', '0020')], sizes))
            self.assertIsNone(stack_check.schedule_error_frame(table + ['other.o: file format ' + file_format, alias], sizes))
        target_row = f'[0] (sec 3)(fl 0x00)(ty 20)(scl 2) (nx 0) 0x0010 {target}'
        alias = f'[1] (sec 3)(fl 0x00)(ty 20)(scl 2) (nx 0) 0x0010 {measured}'
        self.assertEqual(stack_check.schedule_error_frame(['first.obj: file format coff', target_row, alias], sizes),
                         (80, measured))
        self.assertIsNone(stack_check.schedule_error_frame(['first.obj: file format coff', target_row,
                                                            alias.replace('sec 3', 'sec 4')], sizes))

    def test_release_schedule_error_alias_still_requires_the_real_constructor(self):
        patterns = [p for p in gate.required_patterns('desk-diagnose-core', 'release') if 'proposal::invalid_input' in p]
        self.assertEqual(len(patterns), 1)
        original = '_ZN18desk_diagnose_core8schedule8proposal13invalid_input17h0123456789abcdefE'
        emitted = '_ZN18desk_diagnose_core14external_tools7invalid17h123456789abcdef0E'
        measured = {}
        parsed = report.collect([record(64, emitted), record(32)], measured)
        self.assertTrue(report.check_ceiling(parsed, report.HARD_FRAME_LIMIT, patterns))
        for section, binary_format in [('__TEXT,__text', 'mach-o arm64'), ('.text.some_function', 'elf64-x86-64')]:
            table = [f'one.o: file format {binary_format}', f'0000 g F {section} _{original}']
            alias = f'0000 g F {section} _{emitted}'
            self.assertEqual(stack_check.schedule_error_frame(table + [alias], measured), (64, '_' + emitted))
            for different in [[alias.replace('0000', '0040')], [alias.replace(section, '.text.other')],
                              [f'two.o: file format {binary_format}', alias], [f'0000 *UND* _{emitted}']]:
                self.assertIsNone(stack_check.schedule_error_frame(table + different, measured))
        table = ['one.obj: file format coff', f'[0] (sec 3)(fl 0x00)(ty 20)(scl 2) (nx 0) 0x0000 {original}']
        alias = f'[1] (sec 3)(fl 0x00)(ty 20)(scl 2) (nx 0) 0x0000 {emitted}'
        self.assertEqual(stack_check.schedule_error_frame(table + [alias], measured), (64, emitted))
        self.assertIsNone(stack_check.schedule_error_frame(table + [alias.replace('sec 3', 'sec 4')], measured))
        self.assertIsNone(stack_check.schedule_error_frame(table + [alias], {}))
        symbol = report.symbol_key(original)
        self.assertEqual(report.check_ceiling({'frames': {symbol: 64}}, report.HARD_FRAME_LIMIT, patterns), [])
        self.assertTrue(report.check_ceiling({'frames': {symbol: report.HARD_FRAME_LIMIT + 1}}, report.HARD_FRAME_LIMIT, patterns))
        self.assertTrue(report.check_ceiling({'frames': {'desk_diagnose_core::agent_loop::retrieval_accounting::invalid': 64}}, report.HARD_FRAME_LIMIT, patterns))

    def test_schedule_input_boundaries_require_actual_execution(self):
        symbols = [
            'desk_diagnose_core::ui_model_ids::resolve_session_call_with_context',
            'desk_diagnose_core::schedule::proposal::creation',
            'desk_diagnose_core::schedule::proposal::spec',
            'desk_diagnose_core::schedule::proposal::invalid_input',
            'desk_diagnose_core::schedule::management_tools::parse',
        ]
        for symbol in symbols:
            self.assertTrue(report.protected(symbol))
            required = [p for p in gate.REQUIRED['desk-diagnose-core'] if re.search(p, symbol)]
            self.assertTrue(required)
            self.assertEqual(report.check_ceiling({'frames': {symbol: 4096}}, report.HARD_FRAME_LIMIT, required), [])
            self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + symbol + '>': 32}}, report.HARD_FRAME_LIMIT, required))
        for package, host in [('desk-signal', 'desk_signal'), ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
            base = '_<' + host + '::agent_session_store::Store as desk_diagnose_core::seam::SessionSeam>::manage_schedule_tool'
            required = [p for p in gate.REQUIRED[package] if 'manage_schedule_tool' in p]
            self.assertTrue(report.protected(base + '::_{{closure}}'))
            self.assertTrue(report.protected(host + '::schedule_store::proposal::impl::manage_from_session::_{{closure}}'))
            self.assertTrue(report.check_ceiling({'frames': {base: 32}}, report.HARD_FRAME_LIMIT, required))
            self.assertEqual(report.check_ceiling({'frames': {base + '::_{{closure}}': 4096}}, report.HARD_FRAME_LIMIT, required), [])

    def test_conversation_titles_require_real_polls_and_pure_title_logic(self):
        core = 'desk_diagnose_core::agent_loop::title::generate'
        checks = [('desk-diagnose-core', core)]
        for package, host in [('desk-signal', 'desk_signal'), ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
            for method in ('load_title_limit', 'store_title'):
                checks.append((package, host + '::agent_session_store::title::impl::' + method))
        for package, base in checks:
            poll = base + '::_{{closure}}::_{{closure}}'
            patterns = [p for p in gate.REQUIRED[package] if 'title::' in p and ('generate' in p or 'load_title_limit' in p or 'store_title' in p)]
            self.assertTrue(report.protected(poll))
            self.assertTrue(any(re.search(p, poll) for p in patterns))
            parts = poll.split('::')
            mangled = '_ZN' + ''.join(str(len(part)) + part for part in parts) + 'E'
            self.assertEqual(report.collect([record(4096, mangled)])['frames'], {poll: 4096})
            for non_poll in [base, base + '::_{{closure}}', 'core::ptr::drop_in_place::' + poll]:
                self.assertFalse(any(re.search(p, non_poll) for p in patterns))
        for name in ('request', 'parse', 'fallback'):
            symbol = 'desk_diagnose_core::conversation_title::' + name
            self.assertTrue(report.protected(symbol))
            self.assertTrue(any(re.search(p, symbol) for p in gate.REQUIRED['desk-diagnose-core']))

    def test_shared_message_pages_require_execution_frames_and_keep_the_hard_limit(self):
        prefix = 'desk_signal_facade::controller::ai_agent_session::'
        symbols = [prefix + name for name in (
            'project_snapshot_message_page', 'project_snapshot_message_window',
            'SnapshotMessagePageProjection::with_citations',
        )]
        required = gate.REQUIRED['desk-signal-facade']
        frames = {symbol: 4096 for symbol in symbols}
        self.assertEqual(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, required), [])
        for symbol in symbols:
            self.assertTrue(report.protected(symbol))
            missing = {name: size for name, size in frames.items() if name != symbol}
            self.assertTrue(report.check_ceiling({'frames': missing}, report.HARD_FRAME_LIMIT, required))
        frames[symbols[0]] = report.HARD_FRAME_LIMIT + 1
        self.assertTrue(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, required))
        self.assertFalse(report.protected('desk_signal_facade::controller::other::render'))

    def test_unsupported_session_retirement_requires_real_execution(self):
        for package, host in [('desk-signal', 'desk_signal'),
                              ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
            for path in ('agent_subagent_store::retention::close_root_for_subject_on',
                         'agent_session_store::management::retire_unsupported_for_expiry'):
                poll = host + '::' + path + '::_{{closure}}' + ('::_{{closure}}' if 'retire_unsupported' in path else '')
                self.assertTrue(report.protected(poll))
                self.assertTrue(any(re.search(pattern, poll) for pattern in gate.REQUIRED[package]))
        self.assertTrue(report.protected('desk_diagnose_core::session::management::SessionManagementMetadata::decode'))

    def test_retirement_mangled_remarks_survive_filtering(self):
        parts = ['desk_signal', 'agent_session_store', 'management', 'retire_unsupported_for_expiry', '_{{closure}}']
        symbol = '_ZN' + ''.join(f'{len(part)}{part}' for part in parts) + '17h0123456789abcdefE'
        data = report.collect([record(4096, symbol)])
        self.assertEqual(data['frames'], {'::'.join(parts): 4096})

    def test_response_storage_requires_both_trait_and_event_transaction(self):
        for pkg, store, depth in [
            ('desk-signal', 'desk_signal::agent_session_store::SignalAgentSessionStore', 3),
            ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::agent_session_store::AgentSessionStore', 1),
        ]:
            entry = '_<' + store + ' as desk_diagnose_core::seam::SessionSeam>::save_response'
            write = store + '::save_response_with_event'
            for method, count in [(entry, 1), (write, depth)]:
                poll = method + '::_{{closure}}' * count
                self.assertTrue(report.protected(poll))
                self.assertTrue(any(re.search(p, poll) for p in gate.REQUIRED[pkg]))
                self.assertFalse(any(re.search(p, method) for p in gate.REQUIRED[pkg]))

    def test_permission_finalization_covers_actual_transaction_poll(self):
        for package, symbol in [
            ('desk-signal', 'desk_signal::agent_session_store::SignalAgentSessionStore::decide_permission_request_with_authority::_{{closure}}'),
            ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::agent_permission_store::ManagerPermissionStore::decide_with_authority::_{{closure}}'),
        ]:
            self.assertTrue(report.protected(symbol))
            self.assertTrue(any(re.search(pattern, symbol) for pattern in gate.REQUIRED[package]))
        self.assertTrue(report.protected('desk_diagnose_core::permission_grant::apply_automatic_grant_failure'))

    def test_message_page_remarks_survive_the_protected_symbol_filter(self):
        parts = ['desk_signal_facade', 'controller', 'ai_agent_session', 'project_snapshot_message_page']
        symbol = '_ZN' + ''.join(f'{len(part)}{part}' for part in parts) + '17h0123456789abcdefE'
        data = report.collect([record(4096, symbol)])
        self.assertEqual(data['frames'], {'::'.join(parts): 4096})

    def test_direct_memory_writes_require_real_polls_and_keep_physical_identity(self):
        for package, host in [('desk-signal', 'desk_signal'),
                              ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
            constructor = host + '::agent_data_store::memory_write::write_on'
            poll = constructor + '::_{{closure}}'
            patterns = [pattern for pattern in gate.REQUIRED[package] if 'memory_write::write_on' in pattern]
            self.assertEqual(len(patterns), 1)
            data = report.retain_operation_identity({'frames': {poll: 4096}}, package)
            self.assertEqual(data['frames'], {poll: 4096})
            self.assertEqual(report.check_ceiling(data, report.HARD_FRAME_LIMIT, patterns), [])
            self.assertTrue(report.check_ceiling({'frames': {constructor: 64}}, report.HARD_FRAME_LIMIT, patterns))

    def test_native_archive_reader_stays_protected_and_requires_its_poll(self):
        for package, symbol in [('desk-signal', 'desk_signal::model_egress_store::SignalModelEgressStore::read_context_output_with_archive_on'),
                                ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service::ai_call_request::read_context_output_with_archive_on')]:
            poll = symbol + '::_{{closure}}'
            patterns = [pattern for pattern in gate.REQUIRED[package] if 'read_context_output_with_archive_on' in pattern]
            self.assertTrue(report.protected(poll))
            self.assertEqual(report.check_ceiling({'frames':{poll:4096}},report.HARD_FRAME_LIMIT,patterns),[])
            self.assertTrue(report.check_ceiling({'frames':{symbol:64}},report.HARD_FRAME_LIMIT,patterns))

    def test_manager_inlined_schedule_and_admission_require_exact_owner_polls(self):
        host = 'lcxbox_agent_desk_manager::service'
        schedule = host + '::schedule_store::'
        namespace = '_<impl ' + schedule + 'ScheduleStore>::'
        stores = ('_<' + schedule + 'session_host::ManagerScheduleHost as '
                  'desk_agent_data_store::schedule::session::ScheduleHostStores'
                  '<sea_orm::database::transaction::DatabaseTransaction>>::')
        package = 'lcxbox-agent-desk-manager'
        for child, owner in [
            ('::owner_prompt_retention_on', stores + 'owner_prompt_retention'),
            ('::record_prompt_retention_on', stores + 'record_prompt_retention'),
            ('desk_agent_data_store::schedule::resume_claim::claim_continuation_on', schedule + 'resume_claim::' + namespace + 'claim_continuation_on'),
            ('desk_agent_data_store::schedule::resume_admission::agent_retrieval_deadline_on', schedule + 'resume_admission::' + namespace + 'agent_retrieval_deadline_on'),
            ('::agent_data_store::accept_input_on', host + '::agent_run_event_store::ManagerRunEventStore::admit_user_input'),
        ]:
            pattern, = [p for p in gate.required_patterns(package, 'release') if child in p and p.startswith('(?:')]
            poll = owner + '::_{{closure}}'
            self.assertRegex(poll, pattern)
            for invalid in [owner, poll + '::_{{closure}}', 'core::ptr::drop_in_place<' + poll + '>', poll.replace(host, 'desk_signal')]:
                self.assertNotRegex(invalid, pattern)
            debug, = [p for p in gate.required_patterns(package, 'debug') if child in p]
            self.assertNotRegex(poll, debug)

    def test_optimized_memory_helpers_require_the_real_owner_poll(self):
        for package, host in [('desk-signal','desk_signal'), ('lcxbox-agent-desk-manager','lcxbox_agent_desk_manager::service')]:
            for child, owner in [('memory_write::sources::load_on','memory_write::write_on'),
                                 ('memory_write::receipts::collect_on','output_archive::gc::collect_actor_transaction')]:
                original = '^desk_agent_data_store::' + child + r'::_\{\{closure\}\}$'
                constructor = host + '::agent_data_store::' + owner
                poll = constructor + '::_{{closure}}'
                release = [pattern for pattern in gate.required_patterns(package,'release') if child in pattern]
                self.assertEqual(len(release),1)
                self.assertEqual(report.check_ceiling({'frames':{poll:4096}}, report.HARD_FRAME_LIMIT, release),[])
                self.assertTrue(report.check_ceiling({'frames':{poll:report.HARD_FRAME_LIMIT+1}}, report.HARD_FRAME_LIMIT,release))
                for wrong in [constructor,'core::ptr::drop_in_place<'+poll+'>']:
                    self.assertTrue(report.check_ceiling({'frames':{wrong:64}},report.HARD_FRAME_LIMIT,release))
                self.assertIn(original,gate.required_patterns(package,'debug'))
                self.assertTrue(report.check_ceiling({'frames':{poll:4096}},report.HARD_FRAME_LIMIT,[original]))

    def test_entity_relocation_retains_original_report_identity(self):
        old = 'core::ptr::drop_in_place<desk_database::entity::agent_model_output::Model>'
        actual = old.replace('desk_database::entity::', 'desk_agent_data_store::entity::')
        data = report.retain_entity_identity({'frames': {actual: 64}}, 'lcxbox-agent-desk-manager')
        self.assertEqual(data['frames'], {old: 64})
        self.assertEqual(data['entity_symbol_relocations'], {old: actual})
        self.assertEqual(report.check_ceiling(data, report.HARD_FRAME_LIMIT, []), [])
        with self.assertRaisesRegex(ValueError, 'two physical owners'):
            report.retain_entity_identity({'frames': {old: 32, actual: 32}}, 'lcxbox-agent-desk-manager')

    def test_signal_native_quota_extension_is_not_aliased_to_the_shared_counter_view(self):
        native = 'core::ptr::drop_in_place<desk_signal::entity::agent_quota::Model>'
        common = native.replace('desk_signal::entity::', 'desk_agent_data_store::entity::')
        data = report.retain_entity_identity({'frames': {native: 64, common: 32}}, 'desk-signal')
        self.assertEqual(data['frames'], {common: 32, native: 64})


    def test_shared_storage_requires_emitted_snapshot_decoders_and_keeps_hard_ceiling(self):
        required = gate.REQUIRED['desk-agent-data-store']
        frames = {pattern.removeprefix('^').removesuffix('$'): 4096 for pattern in required}
        self.assertEqual(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, required), [])
        for symbol in frames:
            self.assertTrue(report.protected(symbol))
            missing = {key: value for key, value in frames.items() if key != symbol}
            self.assertTrue(report.check_ceiling({'frames': missing}, report.HARD_FRAME_LIMIT, required))
        overflow = dict(frames)
        overflow['desk_agent_data_store::memory_index::prepare_on::_{{closure}}'] = report.HARD_FRAME_LIMIT + 1
        self.assertTrue(report.check_ceiling({'frames': overflow}, report.HARD_FRAME_LIMIT, required))

    def test_published_prompt_requires_original_contract_and_actual_host_polls(self):
        for name in ['TaskPromptRetention::validate', 'is_published_input_label']:
            symbol = 'desk_diagnose_core::schedule::published_input::' + name
            patterns = [pattern for pattern in gate.REQUIRED['desk-diagnose-core'] if pattern == '^' + symbol + '$']
            self.assertEqual(len(patterns), 1)
            self.assertTrue(report.protected(symbol))
            self.assertEqual(report.check_ceiling({'frames': {symbol: 128}}, report.HARD_FRAME_LIMIT, patterns), [])
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            patterns = [pattern for pattern in gate.REQUIRED[package] if any(name in pattern for name in [
                'owner_prompt_retention_on', 'record_prompt_retention_on', 'published_input_retention_on', 'native::inputs::published_on'])]
            self.assertEqual(len(patterns), 4)
            for pattern in patterns:
                constructor = pattern.removeprefix('^').split('.*', 1)[0].rstrip(':')
                poll = constructor + '::_{{closure}}' * pattern.count('closure')
                self.assertTrue(report.protected(poll))
                self.assertTrue(report.check_ceiling({'frames': {constructor: 128}}, report.HARD_FRAME_LIMIT, [pattern]))
                self.assertEqual(report.check_ceiling({'frames': {poll: 256}}, report.HARD_FRAME_LIMIT, [pattern]), [])


    def test_snapshots_require_frozen_policy_and_adoption_polls(self):
        for name in ['read_projection::ReadProjectionProof::snapshot_envelope',
                     'seam::AgentModelDataManifest::validate_for']:
            symbol = 'desk_diagnose_core::ai_agent::' + name
            patterns = [p for p in gate.REQUIRED['desk-diagnose-core'] if p == '^' + symbol + '$']
            self.assertEqual(len(patterns), 1)
            self.assertTrue(report.protected(symbol))
            self.assertEqual(report.check_ceiling({'frames': {symbol: 512}}, report.HARD_FRAME_LIMIT, patterns), [])
            self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + symbol + '>': 32}}, report.HARD_FRAME_LIMIT, patterns))
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            self.assertTrue(any('visible_history::snapshot::prepare_on' in p for p in gate.REQUIRED[package]))
            self.assertTrue(any('visible_history::native::resolve_policy_on' in p for p in gate.REQUIRED[package]))

    def test_history_readers_require_actual_polls(self):
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            prefix = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
            for name in ['owner_source::history_source_on', 'model_sources::validate_history_on']:
                constructor = prefix + '::agent_data_store::' + name
                patterns = [pattern for pattern in gate.REQUIRED[package] if name in pattern]
                self.assertEqual(len(patterns), 1)
                poll = constructor + '::_{{closure}}'
                self.assertTrue(report.protected(poll))
                self.assertEqual(report.check_ceiling({'frames': {poll: 16384}}, report.HARD_FRAME_LIMIT, patterns), [])
                for wrong in [constructor, 'core::ptr::drop_in_place<' + poll + '>']:
                    self.assertTrue(report.check_ceiling({'frames': {wrong: 32}}, report.HARD_FRAME_LIMIT, patterns))



    def test_expired_fresh_context_recovery_requires_the_native_poll(self):
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            prefix = 'desk_signal' if package == 'desk-signal' else 'lcxbox_agent_desk_manager::service'
            patterns = [pattern for pattern in gate.REQUIRED[package]
                        if prefix + '::schedule_store::fresh_recovery' in pattern]
            self.assertEqual(len(patterns), 1)
            constructor = prefix + '::schedule_store::fresh_recovery::_<impl ' + prefix + '::schedule_store::ScheduleStore>::recover_action_free_fresh_task'
            poll = constructor + '::_{{closure}}::_{{closure}}'
            self.assertTrue(report.protected(poll))
            self.assertTrue(report.check_ceiling({'frames': {constructor: 128}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertTrue(report.check_ceiling({'frames': {constructor + '::_{{closure}}': 128}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + poll + '>': 64}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertEqual(report.check_ceiling({'frames': {poll: 65536}}, report.HARD_FRAME_LIMIT, patterns), [])
            shared = 'desk_agent_data_store::schedule::fresh_recovery::'
            for name in ['recover_action_free_fresh_task_on', 'reconcile_expired_fresh_task',
                         'settle_expired_fresh_task', 'children::recover', 'permission::recover']:
                phases = [pattern for pattern in gate.REQUIRED[package] if '^' + shared + name + '.*' in pattern]
                self.assertEqual(len(phases), 1, name)
                phase = shared + name
                self.assertTrue(report.protected(phase))
                self.assertTrue(report.check_ceiling({'frames': {phase: 128}}, report.HARD_FRAME_LIMIT, phases))
                self.assertEqual(report.check_ceiling({'frames': {phase + '::_{{closure}}': 65536}}, report.HARD_FRAME_LIMIT, phases), [])

    def test_fresh_children_settlement_requires_each_shared_phase_poll(self):
        shared = 'desk_agent_data_store::schedule::fresh_children_settlement::'
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            for name in ['settle_fresh_children_wait_on', 'load_fresh_children_wait',
                         'prepare_fresh_children_close', 'close_fresh_children_source',
                         'persist_fresh_children_close']:
                with self.subTest(package=package, name=name):
                    phases = [pattern for pattern in gate.REQUIRED[package] if '^' + shared + name + '.*' in pattern]
                    self.assertEqual(len(phases), 1)
                    phase = shared + name
                    self.assertTrue(report.protected(phase))
                    self.assertTrue(report.check_ceiling({'frames': {phase: 128}}, report.HARD_FRAME_LIMIT, phases))
                    self.assertEqual(report.check_ceiling({'frames': {phase + '::_{{closure}}': 65536}}, report.HARD_FRAME_LIMIT, phases), [])

    def test_fresh_task_entry_requires_its_actual_shared_poll_in_each_host(self):
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            patterns = [pattern for pattern in gate.REQUIRED[package]
                        if 'fresh_task::resume_claimed_fresh_task_turn' in pattern]
            self.assertEqual(len(patterns), 1)
            constructor = 'desk_diagnose_core::agent_loop::fresh_task::resume_claimed_fresh_task_turn'
            poll = constructor + '::_{{closure}}'
            self.assertTrue(report.check_ceiling({'frames': {constructor: 128}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + poll + '>': 64}}, report.HARD_FRAME_LIMIT, patterns))
            self.assertEqual(report.check_ceiling({'frames': {poll: 19632}}, report.HARD_FRAME_LIMIT, patterns), [])

    def test_scheduled_dispatch_requires_shared_flows_and_host_turns_in_each_host(self):
        hosts = {
            'desk-signal': 'desk_signal::schedule_executor',
            'lcxbox-agent-desk-manager': 'lcxbox_agent_desk_manager::service::schedule_executor',
        }
        for package, prefix in hosts.items():
            patterns = [pattern for pattern in gate.REQUIRED[package]
                        if 'schedule::dispatch' in pattern or 'DispatchHost' in pattern]
            self.assertEqual(len(patterns), 4)
            frames = {
                'desk_diagnose_core::schedule::dispatch::dispatch_continuation::{{closure}}': 4096,
                'desk_diagnose_core::schedule::dispatch::dispatch_fresh::{{closure}}': 4096,
                f'<{prefix}::continuation::ContinuationHost as desk_diagnose_core::schedule::dispatch::ContinuationDispatchHost>::run_turn::{{{{closure}}}}': 8192,
                f'<{prefix}::fresh::FreshHost as desk_diagnose_core::schedule::dispatch::FreshDispatchHost>::run_turn::{{{{closure}}}}': 8192,
            }
            for symbol in frames:
                self.assertTrue(report.protected(symbol), symbol)
            self.assertEqual(report.check_ceiling({'frames': frames}, report.HARD_FRAME_LIMIT, patterns), [])
            missing = dict(frames)
            missing.pop('desk_diagnose_core::schedule::dispatch::dispatch_fresh::{{closure}}')
            self.assertTrue(report.check_ceiling({'frames': missing}, report.HARD_FRAME_LIMIT, patterns))

    def test_metadata_required_poll_frames_reject_constructors_and_drop(self):
        for package in ['desk-signal', 'lcxbox-agent-desk-manager']:
            patterns = [pattern for pattern in gate.REQUIRED[package]
                        if 'closure' in pattern and any(name in pattern for name in [
                            'agent_data_store::', 'schedule_store::', 'agent_goal_store::claim_slice',
                            'agent_run_event_store::', 'agent_subagent_store::main_save::'])]
            self.assertEqual(len(patterns), 80 if package == 'desk-signal' else 81)
            for pattern in patterns:
                constructor = pattern.removeprefix('^').split('.*', 1)[0].split(r'::_\{', 1)[0].rstrip(':')
                depth = 2 if pattern.count('closure') == 2 else 1
                poll = constructor + '::_{{closure}}' * depth
                with self.subTest(package=package, pattern=pattern):
                    self.assertTrue(report.check_ceiling({'frames': {constructor: 48}}, report.HARD_FRAME_LIMIT, [pattern]))
                    self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + poll + '>': 64}}, report.HARD_FRAME_LIMIT, [pattern]))
                    if depth == 2:
                        self.assertTrue(report.check_ceiling({'frames': {constructor + '::_{{closure}}': 16}}, report.HARD_FRAME_LIMIT, [pattern]))
                    self.assertEqual(report.check_ceiling({'frames': {poll: 65536}}, report.HARD_FRAME_LIMIT, [pattern]), [])

    def test_upload_required_poll_frames_and_core_functions(self):
        core = gate.required_patterns('desk-diagnose-core', 'debug')
        for fn in ('prepare_upload', 'read_page_observed', 'text_page_with_references', 'text_page_impl'):
            self.assertTrue(any(fn in pattern for pattern in core), fn)
        self.assertEqual(
            report.check_ceiling(
                {'frames': {
                    'desk_diagnose_core::conversation_attachment::upload::prepare_upload': 1024,
                    'desk_diagnose_core::conversation_attachment::read::read_page_observed': 1024,
                    'desk_diagnose_core::conversation_attachment::model_read::text_page_with_references': 1024,
                    'desk_diagnose_core::conversation_attachment::model_read::text_page_impl::_{{closure}}': 1024,
                }},
                report.HARD_FRAME_LIMIT,
                [p for p in core if 'conversation_attachment::' in p],
            ),
            [],
        )
        for package, host in [('desk-signal', 'desk_signal'),
                              ('lcxbox-agent-desk-manager', 'lcxbox_agent_desk_manager::service')]:
            patterns = [p for p in gate.required_patterns(package, 'debug')
                        if any(k in p for k in ('upload_store::', 'agent_attachment_store::', 'enqueue_admitted_input_on', 'admit_uploads_on', 'persist_upload_tails_on'))]
            self.assertEqual(len(patterns), 9 if package == 'desk-signal' else 7)
            for p in patterns:
                ctor = p.removeprefix('^').split(r'::_\{\{closure\}\}', 1)[0]
                poll = ctor + '::_{{closure}}'
                self.assertTrue(report.check_ceiling({'frames': {ctor: 64}}, report.HARD_FRAME_LIMIT, [p]), ctor)
                self.assertTrue(report.check_ceiling({'frames': {'core::ptr::drop_in_place<' + poll + '>': 64}}, report.HARD_FRAME_LIMIT, [p]), poll)
                self.assertEqual(report.check_ceiling({'frames': {poll: 4096}}, report.HARD_FRAME_LIMIT, [p]), [], poll)

    def test_memory_stores_and_shared_contracts_enforce_the_same_ceiling(self):
        for parts in [
            ['desk_diagnose_core', 'ai_agent', 'data_control', 'ProjectionRecovery', 'accept_owner_input'],
            ['desk_signal', 'agent_data_store', 'memory_write', 'write_on'],
            ['desk_signal', 'agent_run_event_store', 'SignalAgentRunEventStore', 'handled_outcome'],
            ['lcxbox_agent_desk_manager', 'service', 'agent_run_event_store', 'ManagerRunEventStore', 'read_user_input_state'],
            ['lcxbox_agent_desk_manager', 'service', 'agent_data_store', 'memory_write', 'write_on'],
            ['lcxbox_agent_desk_manager', 'service', 'agent_goal_store', 'settle_slice_afterimage'],
            ['desk_signal', 'agent_goal_store', 'settle_slice'],
            ['desk_signal', 'agent_goal_store', 'persist_slice_on'],
            ['desk_signal', 'agent_goal_store', 'validate_slice_session_on'],
            ['desk_signal', 'agent_goal_store', 'claim_slice'],
            ['desk_agent_data_store', 'schedule', 'create', 'capture_retrieval_consent_on'],
            ['desk_agent_data_store', 'schedule', 'create', 'capture_definition_consent_on'],
            ['desk_signal', 'schedule_store', 'fresh_session', 'ScheduleStore', 'insert_fresh_session_inner'],
            ['desk_signal', 'schedule_store', 'context_wait', 'ScheduleStore', 'settle_context_wait_inner'],
            ['lcxbox_agent_desk_manager', 'service', 'schedule_store', 'context_wait', 'ScheduleStore', 'lock_context_pause_on'],
            ['lcxbox_agent_desk_manager', 'service', 'schedule_store', 'fresh_session', 'ScheduleStore', 'initialize_fresh_agent_on'],
            ['desk_signal', 'schedule_store', 'resume_admission', 'ScheduleStore', 'agent_retrieval_deadline_on'],
            ['lcxbox_agent_desk_manager', 'service', 'schedule_store', 'resume_claim', 'ScheduleStore', 'claim_continuation_on'],
            ['desk_agent_data_store', 'schedule', 'create', 'create_task_on'],
            ['lcxbox_agent_desk_manager', 'service', 'agent_goal_store', 'scheduler_transition'],
            ['desk_signal', 'schedule_executor', 'SignalScheduleExecutor', 'process_goal'],
            ['lcxbox_agent_desk_manager', 'service', 'schedule_executor', 'goal', 'ScheduleExecutor', 'scan_goals_once'],
            ['desk_diagnose_core', 'ai_agent', 'memory_evidence', 'MemoryEvidenceRetentionProof', 'from_snapshot'],
            ['desk_diagnose_core', 'model_context', 'checkpoint', 'ContextProtectionSet', 'validate_references'],
            ['desk_diagnose_core', 'goal', 'GoalRun', 'finish_agent_context_wait_slice'],
            ['desk_diagnose_core', 'schedule', 'context_wait', 'finish'],
            ['desk_diagnose_core', 'schedule', 'context_wait', 'claim'],
            ['desk_diagnose_core', 'ai_agent', 'data_control', 'memory_forget', 'commit_memory_forget_group'],
            ['desk_diagnose_core', 'ai_agent', 'data_control', 'memory_forget', 'read_memory_forget_group'],
        ]:
            with self.subTest(parts=parts):
                symbol = '_ZN' + ''.join(f'{len(part)}{part}' for part in parts) + '17h0123456789abcdefE'
                result = report.collect([record(report.HARD_FRAME_LIMIT + 1, symbol)])
                self.assertEqual(len(result['frames']), 1)
                self.assertTrue(report.check_ceiling(result, report.HARD_FRAME_LIMIT, []))

    def test_portable_ceiling_also_requires_its_critical_families(self):
        result = report.collect([record(65537)])
        self.assertTrue(report.check_ceiling(result, 65536, ['run_inner_impl']))
        self.assertTrue(report.check_ceiling(result, 131072, ['missing']))
        self.assertEqual(report.check_ceiling(result, 131072, ['run_inner_impl']), [])

    def test_llvm_optimized_symbol_suffix(self):
        symbol = '_ZN18desk_diagnose_core10agent_loop14run_inner_impl17h0123456789abcdefE.llvm.123456789'
        self.assertEqual(report.collect([record(32, symbol)])['frames'],
                         {'desk_diagnose_core::agent_loop::run_inner_impl': 32})

    def test_raw_rustc_diagnostics_are_parsed(self):
        diagnostic = json.loads(record(131136))['message']
        self.assertEqual(report.collect([json.dumps(diagnostic)])['records'], 1)

    def test_large_frames_and_duplicate_monomorphizations(self):
        result = report.collect([record(64), 'not JSON', record(131136)])
        self.assertEqual(result['records'], 2)
        self.assertEqual(list(result['frames'].values()), [131136])
        self.assertEqual(list(result['frames']), ['desk_diagnose_core::agent_loop::run_inner_impl'])

    def test_empty_cached_or_changed_format_fails_closed(self):
        for lines in ([], ['{"reason":"compiler-artifact","fresh":true}'], ['{"message":"unknown format"}']):
            with self.assertRaises(ValueError):
                report.collect(lines)

    def test_unknown_symbol_format_fails_closed(self):
        with self.assertRaises(ValueError):
            report.collect([record(123, '_Ragent_loop')])

    def test_growth_below_hard_limit_needs_no_historical_allowance(self):
        for size in [32, 4096, report.HARD_FRAME_LIMIT]:
            self.assertEqual(report.check_ceiling({'frames': {'current::poll': size}}, report.HARD_FRAME_LIMIT, []), [])
        self.assertTrue(report.check_ceiling({'frames': {'current::poll': report.HARD_FRAME_LIMIT + 1}}, report.HARD_FRAME_LIMIT, []))

    def test_gate_does_not_load_or_compare_historical_budgets(self):
        with tempfile.TemporaryDirectory() as directory:
            argv = ['run.py', '--workspace', directory, '--package', 'desk-diagnose-core',
                    '--output', str(Path(directory) / 'frames.json')]
            with mock.patch('sys.argv', argv), mock.patch.object(gate.subprocess, 'call', return_value=0) as call, \
                 mock.patch.object(gate.subprocess, 'check_output', side_effect=AssertionError('historical lookup')):
                self.assertEqual(gate.main(), 0)
            command = call.call_args.args[0]
            self.assertNotIn('--baseline', command)
            self.assertNotIn('--previous-baseline', command)
            self.assertEqual(command[command.index('--ceiling') + 1], str(report.HARD_FRAME_LIMIT))

    def test_checker_enforces_hard_limit_by_default(self):
        for size, expected in [(report.HARD_FRAME_LIMIT, 0), (report.HARD_FRAME_LIMIT + 1, 1)]:
            with self.subTest(size=size), tempfile.TemporaryDirectory() as directory:
                argv = ['check.py', '--workspace', directory, '--package', 'desk-diagnose-core',
                        '--output', str(Path(directory) / 'frames.json')]
                with mock.patch('sys.argv', argv), \
                     mock.patch.object(stack_check.subprocess, 'check_output', return_value='rustc test\nhost: test'), \
                     mock.patch.object(stack_check, 'known_overflow_probe'), \
                     mock.patch.object(stack_check, 'collect_package', return_value={'records': 1, 'frames': {'current::poll': size}}), \
                     mock.patch.object(stack_check, 'workspace_identity', return_value={}), \
                     mock.patch.object(stack_check, 'build_configuration', return_value={}), \
                     contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(stack_check.main(), expected)


if __name__ == '__main__':
    unittest.main()
