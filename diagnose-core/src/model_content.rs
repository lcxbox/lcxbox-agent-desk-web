//! Model-visible content built only from pieces whose source is known.
//!
//! Every byte a model sees is a server constant, an argument of the model
//! call being answered, text carrying the label it was read under, or text
//! explicitly marked unverified. The label of a message is computed from the
//! pieces (see [`crate::model_message_labels::composed_envelope`]); callers
//! never choose whether a result registers.
//!
//! The piece types bound what can be written, not whether the right piece was
//! chosen: wrapping device text in [`ModelArg`] or a wrong [`Sourced`] label
//! is a programming error that review and the guard tests catch.

use crate::chat::ToolCall;
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    data_lineage::{DataEnvelope, DestinationIdentity},
};
use serde::Serialize;
use std::{collections::BTreeMap, fmt::Display};

pub mod stored;
pub use stored::{Stored, StoredOrigin, StoredRoot, StoredSpec, StoredTextSource};
pub mod tool_error;
pub use tool_error::ToolError;

#[doc(hidden)]
pub mod __private {
    /// Implemented only by the piece impls below and the declaration macros.
    pub trait Sealed {}
}

/// What one piece adds to the label of the content it is part of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    /// Calls whose arguments appear, as (call id, issuing output id).
    pub(crate) args: Vec<(String, Option<String>)>,
    /// Labels of in-request data the content repeats, by envelope id.
    pub(crate) parents: BTreeMap<String, DataEnvelope>,
    /// Roots of stored text the content repeats, by envelope id.
    pub(crate) stored: BTreeMap<String, StoredRoot>,
    /// Stored text whose roots are bound to the model destination later.
    pub(crate) unbound: Vec<StoredSpec>,
    /// Whether any piece is text no source vouches for.
    pub(crate) unverified: bool,
}

impl Sources {
    /// Whether the content is fixed or server-built text alone.
    pub fn is_server_only(&self) -> bool {
        self.args.is_empty()
            && self.parents.is_empty()
            && self.stored.is_empty()
            && self.unbound.is_empty()
            && !self.unverified
    }

    pub(crate) fn merge(&mut self, other: &Sources) {
        self.args.extend(other.args.iter().cloned());
        for (id, label) in &other.parents {
            self.parents
                .entry(id.clone())
                .or_insert_with(|| label.clone());
        }
        for (id, root) in &other.stored {
            self.stored
                .entry(id.clone())
                .or_insert_with(|| root.clone());
        }
        for spec in &other.unbound {
            if !self.unbound.contains(spec) {
                self.unbound.push(spec.clone());
            }
        }
        self.unverified |= other.unverified;
    }
}

/// A value that may appear in model-visible content. Bare `String` is not a
/// piece; wrap it in the piece type naming its source.
pub trait ContentPiece: Serialize + __private::Sealed {
    fn collect(&self, sources: &mut Sources);
}

/// A server constant: literals, numbers, flags and enums declared with
/// [`const_piece!`]. It adds nothing to the label.
pub trait ConstValue: ContentPiece {}

macro_rules! const_impls {
    ($($ty:ty),* $(,)?) => {
        $(
            impl __private::Sealed for $ty {}
            impl ContentPiece for $ty {
                fn collect(&self, _: &mut Sources) {}
            }
            impl ConstValue for $ty {}
        )*
    };
}

const_impls!(&'static str, bool, u8, u16, u32, u64, usize, i32, i64);

/// Declares a serializable type, such as a status enum, as a server constant.
#[macro_export]
macro_rules! const_piece {
    ($($ty:ty),* $(,)?) => {
        $(
            impl $crate::model_content::__private::Sealed for $ty {}
            impl $crate::model_content::ContentPiece for $ty {
                fn collect(&self, _: &mut $crate::model_content::Sources) {}
            }
            impl $crate::model_content::ConstValue for $ty {}
        )*
    };
}

/// An identifier the server generated, such as a proposal, request or task id.
/// Never wrap text a model, device or owner supplied.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ServerId(String);

impl ServerId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ServerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

const_piece!(ServerId);

/// Text the server built only from its own constants, clock, registries and
/// state, such as the current time or the capability index. Never wrap text
/// a model, device or owner supplied; cite such text with
/// [`ContentBuilder::cite`] instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ServerText(String);

impl ServerText {
    pub fn generated(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ServerText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

const_piece!(ServerText);

/// Server text assembled only from literals and constant values, such as a
/// note with version numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ConstText(String);

impl ConstText {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(mut self, text: &'static str) -> Self {
        self.0.push_str(text);
        self
    }

    pub fn value<T: ConstValue + Display>(mut self, value: T) -> Self {
        use std::fmt::Write;
        let _ = write!(self.0, "{value}");
        self
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ConstText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

const_piece!(ConstText);

impl<T: ContentPiece> __private::Sealed for Option<T> {}
impl<T: ContentPiece> ContentPiece for Option<T> {
    fn collect(&self, sources: &mut Sources) {
        if let Some(value) = self {
            value.collect(sources);
        }
    }
}

impl<T: ContentPiece> __private::Sealed for Vec<T> {}
impl<T: ContentPiece> ContentPiece for Vec<T> {
    fn collect(&self, sources: &mut Sources) {
        for value in self {
            value.collect(sources);
        }
    }
}

impl<T: ContentPiece> __private::Sealed for Box<T> {}
impl<T: ContentPiece> ContentPiece for Box<T> {
    fn collect(&self, sources: &mut Sources) {
        (**self).collect(sources);
    }
}

/// A value taken from the arguments of the model call being answered. Its
/// label parent is the output that issued the call. It is not
/// deserializable: it exists only through [`ModelArg::of_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelArg<T> {
    value: T,
    call_id: String,
    issuing_output: Option<String>,
}

impl<T> ModelArg<T> {
    /// Wraps `value` read from `call`'s arguments. `issuing` is the label of
    /// the model output that made the call, absent in unlabelled sessions.
    pub fn of_call(call: &ToolCall, issuing: Option<&DataEnvelope>, value: T) -> Self {
        Self {
            value,
            call_id: call.id.clone(),
            issuing_output: issuing.map(|label| label.envelope_id.clone()),
        }
    }

    pub fn get(&self) -> &T {
        &self.value
    }

    /// Derives another value from the same argument, keeping its binding.
    pub fn map<U>(&self, f: impl FnOnce(&T) -> U) -> ModelArg<U> {
        ModelArg {
            value: f(&self.value),
            call_id: self.call_id.clone(),
            issuing_output: self.issuing_output.clone(),
        }
    }
}

impl<T: Serialize> Serialize for ModelArg<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

impl<T: Serialize> __private::Sealed for ModelArg<T> {}
impl<T: Serialize> ContentPiece for ModelArg<T> {
    fn collect(&self, sources: &mut Sources) {
        sources
            .args
            .push((self.call_id.clone(), self.issuing_output.clone()));
    }
}

/// A value read under its own label in this request, such as a device read,
/// a retrieved memory or an attachment page. The label becomes a parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced<T> {
    value: T,
    label: DataEnvelope,
}

impl<T> Sourced<T> {
    pub fn new(value: T, label: DataEnvelope) -> Self {
        Self { value, label }
    }

    pub fn get(&self) -> &T {
        &self.value
    }

    pub fn label(&self) -> &DataEnvelope {
        &self.label
    }
}

impl<T: Serialize> Serialize for Sourced<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

impl<T: Serialize> __private::Sealed for Sourced<T> {}
impl<T: Serialize> ContentPiece for Sourced<T> {
    fn collect(&self, sources: &mut Sources) {
        sources
            .parents
            .entry(self.label.envelope_id.clone())
            .or_insert_with(|| self.label.clone());
    }
}

/// Text no source vouches for, such as a host's raw error. Content holding
/// it never registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Unverified(String);

impl Unverified {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl __private::Sealed for Unverified {}
impl ContentPiece for Unverified {
    fn collect(&self, sources: &mut Sources) {
        sources.unverified = true;
    }
}

/// Declares a JSON receipt whose every field is a [`ContentPiece`]. A field
/// of a bare `String` type fails to compile.
///
/// ```
/// desk_diagnose_core::model_receipt! {
///     struct Receipt { status: &'static str, count: u32 }
/// }
/// ```
///
/// ```compile_fail
/// desk_diagnose_core::model_receipt! {
///     struct Leaky { status: &'static str, text: String }
/// }
/// ```
#[macro_export]
macro_rules! model_receipt {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $($(#[$field_meta:meta])* $field_vis:vis $field:ident : $ty:ty),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(::serde::Serialize)]
        $vis struct $name {
            $($(#[$field_meta])* $field_vis $field: $ty,)*
        }

        impl $crate::model_content::__private::Sealed for $name {}
        impl $crate::model_content::ContentPiece for $name {
            fn collect(&self, sources: &mut $crate::model_content::Sources) {
                $($crate::model_content::ContentPiece::collect(&self.$field, sources);)*
                let _ = sources;
            }
        }
    };
}

/// Model-visible text with the sources of every piece it contains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContent {
    /// Only direct tool results may project this optional, separately verified feedback.
    /// Nested receipts, notices and generic builders never inherit it.
    pub(crate) review_feedback: Option<Box<str>>,
    text: String,
    sources: Sources,
}

/// Content nested in a receipt field keeps its sources.
impl Serialize for ModelContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl __private::Sealed for ModelContent {}
impl ContentPiece for ModelContent {
    fn collect(&self, sources: &mut Sources) {
        sources.merge(&self.sources);
    }
}

impl ModelContent {
    /// A fixed server text.
    pub fn constant(text: &'static str) -> Self {
        Self {
            review_feedback: None,
            text: text.into(),
            sources: Sources::default(),
        }
    }

    /// The JSON form of a receipt declared with [`model_receipt!`].
    pub fn json<T: ContentPiece>(value: &T) -> Result<Self, AgentError> {
        let text = serde_json::to_string(value).map_err(|_| invalid_content())?;
        let mut sources = Sources::default();
        value.collect(&mut sources);
        Ok(Self {
            text,
            sources,
            review_feedback: None,
        })
    }

    pub fn builder() -> ContentBuilder {
        ContentBuilder::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn sources(&self) -> &Sources {
        &self.sources
    }

    pub fn is_unverified(&self) -> bool {
        self.sources.unverified
    }

    /// Assembles content from text and the sources gathered for it, such as
    /// runtime instructions appended piece by piece.
    pub(crate) fn from_parts(text: String, sources: Sources) -> Self {
        Self {
            text,
            sources,
            review_feedback: None,
        }
    }

    /// Server-built text alone; see [`ServerText`].
    pub fn server_text(text: impl Into<String>) -> Self {
        Self {
            review_feedback: None,
            text: text.into(),
            sources: Sources::default(),
        }
    }

    /// Binds the roots of stored text gathered without a destination to
    /// `destinations`, the model the content is sent to.
    pub fn bind(&mut self, destinations: &[DestinationIdentity]) -> Result<(), AgentError> {
        for spec in std::mem::take(&mut self.sources.unbound) {
            let root = spec.root(destinations.to_vec())?;
            self.sources
                .stored
                .entry(root.label.envelope_id.clone())
                .or_insert(root);
        }
        Ok(())
    }

    /// Roots of the stored text this content repeats, in id order.
    pub fn stored_roots(&self) -> Vec<StoredRoot> {
        self.sources.stored.values().cloned().collect()
    }
}

/// Concatenates pieces into one [`ModelContent`].
#[derive(Debug, Default)]
pub struct ContentBuilder {
    text: String,
    sources: Sources,
}

impl ContentBuilder {
    pub fn text(mut self, text: &'static str) -> Self {
        self.text.push_str(text);
        self
    }

    pub fn value<T: ConstValue + Display>(mut self, value: T) -> Self {
        use std::fmt::Write;
        let _ = write!(self.text, "{value}");
        self
    }

    pub fn arg<T: Serialize + Display>(mut self, arg: &ModelArg<T>) -> Self {
        use std::fmt::Write;
        let _ = write!(self.text, "{}", arg.get());
        arg.collect(&mut self.sources);
        self
    }

    pub fn sourced<T: Serialize + Display>(mut self, piece: &Sourced<T>) -> Self {
        use std::fmt::Write;
        let _ = write!(self.text, "{}", piece.get());
        piece.collect(&mut self.sources);
        self
    }

    /// Text that repeats data read under every one of `labels`, such as
    /// references gathered from several earlier results. Each label becomes
    /// a parent.
    pub fn sourced_from(mut self, text: &str, labels: &[DataEnvelope]) -> Self {
        self.text.push_str(text);
        for label in labels {
            Sourced::new((), label.clone()).collect(&mut self.sources);
        }
        self
    }

    /// Server-built text; see [`ServerText`].
    pub fn server(mut self, text: &ServerText) -> Self {
        self.text.push_str(&text.0);
        self
    }

    /// Records that text appended through [`Self::server`] repeats `spec`'s
    /// stored text, so its root becomes a parent once bound.
    pub fn cite(mut self, spec: StoredSpec) -> Self {
        if !self.sources.unbound.contains(&spec) {
            self.sources.unbound.push(spec);
        }
        self
    }

    /// Stored text whose root is bound to the destination later, by
    /// [`ModelContent::bind`].
    pub fn stored_spec(mut self, spec: StoredSpec) -> Self {
        self.text.push_str(&spec.text);
        if !self.sources.unbound.contains(&spec) {
            self.sources.unbound.push(spec);
        }
        self
    }

    pub fn stored<T: Serialize + Display>(mut self, piece: &Stored<T>) -> Self {
        use std::fmt::Write;
        let _ = write!(self.text, "{}", piece.get());
        piece.collect(&mut self.sources);
        self
    }

    pub fn unverified(mut self, piece: &Unverified) -> Self {
        self.text.push_str(piece.as_str());
        piece.collect(&mut self.sources);
        self
    }

    /// Appends another content with all of its sources.
    pub fn content(mut self, content: &ModelContent) -> Self {
        self.text.push_str(&content.text);
        self.sources.merge(&content.sources);
        self
    }

    /// Appends a receipt's JSON form.
    pub fn json<T: ContentPiece>(self, value: &T) -> Result<Self, AgentError> {
        let content = ModelContent::json(value)?;
        Ok(self.content(&content))
    }

    pub fn build(self) -> ModelContent {
        ModelContent {
            review_feedback: None,
            text: self.text,
            sources: self.sources,
        }
    }
}

/// How a composed message is labelled: the model output whose call it
/// answers (absent for projections not tied to a call), the call or message
/// id its label binds, what kind of result it is, and whether it exists only
/// in one model request.
#[derive(Debug, Clone, Copy)]
pub struct Labelling<'a> {
    pub issuing: Option<&'a DataEnvelope>,
    pub call_id: &'a str,
    pub source: crate::model_message_labels::ServerResultSource,
    pub request_only: bool,
}

impl crate::chat::ChatMessage {
    /// A message whose text and label both come from `content`.
    pub fn from_content(
        role: crate::chat::ChatRole,
        message_id: impl Into<String>,
        content: &ModelContent,
        labelling: Labelling<'_>,
    ) -> Result<Self, AgentError> {
        Self::text(message_id, role, String::new()).with_content(content, labelling)
    }

    /// This message with its text and label taken from `content`.
    pub fn with_content(
        mut self,
        content: &ModelContent,
        labelling: Labelling<'_>,
    ) -> Result<Self, AgentError> {
        self.data_envelope = crate::model_message_labels::composed_envelope(
            content,
            labelling.issuing,
            labelling.call_id,
            labelling.source,
            labelling.request_only,
        )?;
        self.review_feedback = content.review_feedback.clone();
        self.text = content.text().into();
        self.stored_roots = content.stored_roots();
        self.sent_model_output = None;
        Ok(self)
    }

    /// This message with `content`'s text under `label`, computed for it
    /// elsewhere: by a host tool seam, or as a reference projection.
    pub fn with_host_label(mut self, content: &ModelContent, label: Option<DataEnvelope>) -> Self {
        self.text = content.text().into();
        self.stored_roots = content.stored_roots();
        self.data_envelope = label;
        self.sent_model_output = None;
        self
    }

    /// The result of call `call_id` labelled under the producing tool's own
    /// name; see [`crate::model_message_labels::named_envelope`].
    pub fn tool_result_named(
        message_id: impl Into<String>,
        call_id: &str,
        content: &ModelContent,
        issuing: Option<&DataEnvelope>,
        tool_name: &str,
    ) -> Result<Self, AgentError> {
        let label = crate::model_message_labels::named_envelope(
            content, issuing, call_id, tool_name, false,
        )?;
        Ok(Self::tool_result(message_id, call_id, String::new()).with_host_label(content, label))
    }

    /// This message repeated under `message_id` for one request. The repeat
    /// carries the same text, sourced from this message's own label; an
    /// unlabelled message stays unlabelled.
    pub fn repeat_as(
        &self,
        message_id: impl Into<String>,
        source: crate::model_message_labels::ServerResultSource,
    ) -> Result<Self, AgentError> {
        let message_id = message_id.into();
        let mut repeat = self.clone();
        repeat.data_envelope = match &self.data_envelope {
            Some(label) => {
                let content = ModelContent::builder()
                    .sourced(&Sourced::new(self.text.clone(), label.clone()))
                    .build();
                crate::model_message_labels::composed_envelope(
                    &content,
                    Some(label),
                    &message_id,
                    source,
                    true,
                )?
            }
            None => None,
        };
        repeat.message_id = message_id;
        Ok(repeat)
    }

    /// The persisted result of call `call_id`, issued by `issuing`.
    pub fn tool_result_from(
        message_id: impl Into<String>,
        call_id: &str,
        content: &ModelContent,
        issuing: Option<&DataEnvelope>,
        source: crate::model_message_labels::ServerResultSource,
    ) -> Result<Self, AgentError> {
        use crate::model_message_labels::ServerResultSource as Source;
        use desk_agent_protocol::agent_event::ToolStatus as Status;
        let mut message = Self::tool_result(message_id, call_id, String::new()).with_content(
            content,
            Labelling {
                issuing,
                call_id,
                source,
                request_only: false,
            },
        )?;
        message.tool_status = Some(match source {
            Source::UnloadedToolCall => Status::NotLoaded,
            Source::UnavailableToolCall => Status::Unavailable,
            Source::InvalidDesktopId
            | Source::UnsupportedUiAction
            | Source::InvalidToolArguments
            | Source::InvalidServerBoundWebEvidence => Status::InvalidInput,
            Source::SupersedeToolCall | Source::SupersededToolCall => Status::Superseded,
            Source::PermissionPauseToolCall
            | Source::DirectoryPauseToolCall
            | Source::PermissionResumeNotExecuted
            | Source::ProposalPauseToolCall
            | Source::HaltedToolCall
            | Source::LeaseLostToolCall => Status::Skipped,
            Source::PermissionDenied
            | Source::TaskPermissionDenied
            | Source::PermissionProposalRejected => Status::Denied,
            Source::DirectoryProposalPending | Source::GoalOpenPending => Status::Waiting,
            Source::ExecutionOutcomeUnknown | Source::BackgroundTaskOutcomeUnknown => {
                Status::Unknown
            }
            Source::ToolBudgetAdmissionFailed
            | Source::InactiveGrantToolCall
            | Source::ApprovedInputMismatch
            | Source::RepeatLimitToolCall
            | Source::FreshVisualVerificationRequired => Status::NotExecuted,
            _ => return Ok(message),
        });
        Ok(message)
    }
}

fn invalid_content() -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: "model-visible content cannot be built safely".into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod guard_tests;
