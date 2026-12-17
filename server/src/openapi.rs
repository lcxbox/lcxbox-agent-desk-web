use desk_agent_protocol::schedule::management::{
    ScheduleManagementRequest, ScheduleManagementResponse,
};
use desk_signal::controller::device_code::{
    DeviceCodeBatchDeleteParams, DeviceCodeItem, DeviceCodeListResult,
};
use desk_signal_facade::model::{
    connection::{ConnectionScope, ConnectionsFetchedData},
    desk_settings::DeskSettings,
    media_capability::VideoEncoderCapabilityWireItem,
    media_pipeline::MediaPipelineStateData,
    remote_session::{
        AudioEncoderId, AudioPipelineSettings, RemoteSessionSettings, RemoteSessionSettingsApplied,
        SuggestedSessionSettings, SuggestedVideoEncoder, SystemAudioCaptureStateData,
    },
    signal::{
        RemoteAccessInitializedData, RequestRemoteModel, SessionTargetDescriptor,
        SessionTargetListData, SignalingModel,
    },
    terminal::{TerminalInputData, TerminalOutputData, TerminalResizeData},
};
use desk_turn::model::{TurnInterface, TurnSettings};
use desk_utils::error::DeskErrorCode;
use utoipa::OpenApi;

use crate::controller::virtual_display::VirtualDisplayDriverStatusResponse;
use crate::model::{
    data_channel::SignalRequestControlData,
    file_transfer::FileTransferMessage,
    info::{BackendDiagnosticItem, BackendDiagnosticSection, BackendDiagnosticStatus, BackendInfo},
    security_approval::SecurityApprovalEventPayload,
    settings::{TraversalMode, TurnClientSettings},
};
use desk_input_injection::model::data_channel::{KeyboardEventData, MouseEventData};

/// API version
#[derive(OpenApi)]
#[openapi(components(schemas(
    desk_agent_protocol::ai_agent::AiAgentAsk,
    ScheduleManagementRequest,
    ScheduleManagementResponse,
    SignalingModel,
    RequestRemoteModel,
    SessionTargetDescriptor,
    SessionTargetListData,
    RemoteAccessInitializedData,
    DeskSettings,
    KeyboardEventData,
    MouseEventData,
    SignalRequestControlData,
    ConnectionsFetchedData,
    ConnectionScope,
    TerminalInputData,
    TerminalOutputData,
    TerminalResizeData,
    FileTransferMessage,
    DeviceCodeItem,
    DeviceCodeListResult,
    DeviceCodeBatchDeleteParams,
    BackendInfo,
    BackendDiagnosticSection,
    BackendDiagnosticItem,
    BackendDiagnosticStatus,
    SecurityApprovalEventPayload,
    TurnSettings,
    TurnInterface,
    TurnClientSettings,
    TraversalMode,
    VirtualDisplayDriverStatusResponse,
    // Not referenced by any body: `RestResponse.code` is a bare `i32` on the
    // wire. Publishing the enum anyway is what lets the generated client expose
    // named constants instead of the numbers being mirrored by hand.
    desk_agent_protocol::ai_agent::skill::SkillExportFormat,
    DeskErrorCode,
    desk_signal_facade::model::model_metrics::MetricGroupSort,
                desk_signal_facade::model::model_metrics::MetricRecordKind,
                desk_signal_facade::model::model_metrics::MetricLatency,
    MediaPipelineStateData,
    SuggestedSessionSettings,
    SuggestedVideoEncoder,
    VideoEncoderCapabilityWireItem,
    RemoteSessionSettings,
    AudioPipelineSettings,
    AudioEncoderId,
    RemoteSessionSettingsApplied,
    SystemAudioCaptureStateData,
)))]
pub struct ExtraSchemas;
