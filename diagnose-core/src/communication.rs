//! Pure canonicalization and sealing logic for communication providers.
//!
//! Edge adapters resolve remote identities from the already logged-in target
//! application, but they cannot choose the bytes an exact send grant covers.
//! OSS and Manager use this module to produce and verify the same member and
//! payload digests.

use desk_agent_protocol::communication::{
    CommunicationContractError, LocalDraftDocument, RecipientDisplayWarning, RecipientRole,
};
use url::Host;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalEmailAddress {
    pub value: String,
    pub display_warnings: Vec<RecipientDisplayWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommunicationSealError {
    InvalidContract(CommunicationContractError),
    InvalidEmailAddress,
    CanonicalSerialization(String),
    GroupSnapshotDigestMismatch,
    SnapshotDigestMismatch,
}

impl std::fmt::Display for CommunicationSealError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidContract(error) => write!(formatter, "{error}"),
            Self::InvalidEmailAddress => formatter.write_str("email address is invalid"),
            Self::CanonicalSerialization(error) => {
                write!(
                    formatter,
                    "communication canonical serialization failed: {error}"
                )
            }
            Self::GroupSnapshotDigestMismatch => {
                formatter.write_str("group member snapshot digest mismatch")
            }
            Self::SnapshotDigestMismatch => {
                formatter.write_str("send payload snapshot digest mismatch")
            }
        }
    }
}

impl std::error::Error for CommunicationSealError {}

impl From<CommunicationContractError> for CommunicationSealError {
    fn from(value: CommunicationContractError) -> Self {
        Self::InvalidContract(value)
    }
}

/// Canonicalize one mailbox for exact display and comparison. The local part
/// remains case-sensitive; the domain becomes lower-case IDNA ASCII. The
/// adapter-owned stable ID remains the final delivery authority.
pub fn canonicalize_email_address(
    raw: &str,
) -> Result<CanonicalEmailAddress, CommunicationSealError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > desk_agent_protocol::communication::MAX_ADDRESS_BYTES
        || trimmed.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || is_bidi_or_invisible_control(character)
        })
    {
        return Err(CommunicationSealError::InvalidEmailAddress);
    }
    let Some((local, domain)) = trimmed.rsplit_once('@') else {
        return Err(CommunicationSealError::InvalidEmailAddress);
    };
    if local.is_empty()
        || domain.is_empty()
        || local.contains('@')
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || local.contains([',', ';', '<', '>', '(', ')', '[', ']'])
    {
        return Err(CommunicationSealError::InvalidEmailAddress);
    }
    let Host::Domain(ascii_domain) =
        Host::parse(domain).map_err(|_| CommunicationSealError::InvalidEmailAddress)?
    else {
        return Err(CommunicationSealError::InvalidEmailAddress);
    };
    if !ascii_domain.contains('.')
        || ascii_domain.starts_with('-')
        || ascii_domain.ends_with('-')
        || ascii_domain.len() > 253
    {
        return Err(CommunicationSealError::InvalidEmailAddress);
    }

    let has_ascii = trimmed
        .chars()
        .any(|character| character.is_ascii_alphanumeric());
    let has_non_ascii = !trimmed.is_ascii();
    let mut display_warnings = Vec::new();
    if has_non_ascii {
        display_warnings.push(RecipientDisplayWarning::UnicodeAddress);
    }
    if has_ascii && has_non_ascii {
        display_warnings.push(RecipientDisplayWarning::MixedAsciiAndNonAscii);
    }
    display_warnings.sort();
    display_warnings.dedup();

    Ok(CanonicalEmailAddress {
        value: format!("{local}@{}", ascii_domain.to_ascii_lowercase()),
        display_warnings,
    })
}

/// Group-member digest helpers are removed with site-specific send payloads;
/// keep local draft rendering and email address canonicalization for desktop handoffs.
///
/// Render a local-only draft as inert UTF-8 text. This intentionally does not
/// emit HTML, Markdown, MIME, clickable links, remote images, or executable
/// fields. A later edge adapter must resolve recipients and build a new
/// immutable payload rather than treating these bytes as send authority.
pub fn render_local_draft_text(
    draft: &LocalDraftDocument,
) -> Result<Vec<u8>, CommunicationSealError> {
    draft.validate()?;
    let mut output = String::from("LCXBOX LOCAL COMMUNICATION DRAFT\n");
    output.push_str("UNVERIFIED RECIPIENT INTENT - NOT SENT\n\n");
    for role in [
        RecipientRole::To,
        RecipientRole::Cc,
        RecipientRole::Bcc,
        RecipientRole::ChatDestination,
    ] {
        let values = draft
            .recipients
            .iter()
            .filter(|recipient| recipient.role == role)
            .map(|recipient| match &recipient.display_name {
                Some(name) => format!("{name} <{}>", recipient.address),
                None => recipient.address.clone(),
            })
            .collect::<Vec<_>>();
        if !values.is_empty() {
            output.push_str(match role {
                RecipientRole::To => "To: ",
                RecipientRole::Cc => "Cc: ",
                RecipientRole::Bcc => "Bcc: ",
                RecipientRole::ChatDestination => "Chat destination: ",
            });
            output.push_str(&values.join(", "));
            output.push('\n');
        }
    }
    output.push_str("Subject: ");
    output.push_str(&draft.subject);
    output.push_str("\n\n");
    output.push_str(&draft.body_plain_text);
    if !output.ends_with('\n') {
        output.push('\n');
    }
    if !draft.attachment_labels.is_empty() {
        output.push_str("\nAttachment references (not embedded):\n");
        for label in &draft.attachment_labels {
            output.push_str("- ");
            output.push_str(label);
            output.push('\n');
        }
    }
    Ok(output.into_bytes())
}

fn is_bidi_or_invisible_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
    )
}

#[cfg(test)]
mod tests {
    use desk_agent_protocol::communication::{
        COMMUNICATION_SCHEMA_VERSION, LocalDraftDocument, LocalDraftRecipient, RecipientRole,
    };

    use super::*;

    #[test]
    fn email_domain_is_idna_canonical_and_unicode_is_visible() {
        let canonical = canonicalize_email_address("User@BÜCHER.example").unwrap();
        assert_eq!(canonical.value, "User@xn--bcher-kva.example");
        assert_eq!(
            canonical.display_warnings,
            vec![
                RecipientDisplayWarning::UnicodeAddress,
                RecipientDisplayWarning::MixedAsciiAndNonAscii,
            ]
        );
        assert!(canonicalize_email_address("a@example.com\u{202e}").is_err());
    }

    #[test]
    fn local_draft_is_inert_and_explicitly_unsent() {
        let bytes = render_local_draft_text(&LocalDraftDocument {
            schema_version: COMMUNICATION_SCHEMA_VERSION,
            recipients: vec![LocalDraftRecipient {
                role: RecipientRole::To,
                address: "alice@example.com".into(),
                display_name: Some("Alice".into()),
            }],
            subject: "Report".into(),
            body_plain_text: "Review https://example.com before sending.".into(),
            attachment_labels: vec!["report.docx".into()],
        })
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("UNVERIFIED RECIPIENT INTENT - NOT SENT"));
        assert!(text.contains("To: Alice <alice@example.com>"));
        assert!(!text.contains("<html"));
        assert!(!text.contains("Content-Type:"));
    }
}
