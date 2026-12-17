use std::fmt;

use actix_web::http::header::HeaderMap;
use desk_server_version::MIN_CLIENT_API_VERSION;
use desk_utils::error::DeskErrorCode;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::model::{os::OperationSystemEnum, signal::RemoteDeskTypeEnum};

/// HTTP request header carrying the client's main API version.
pub const HEADER_CLIENT_API_VERSION: &str = "X-Lcxbox-Api-Version";
/// HTTP request header carrying the client's monotonic build number (`0` allowed).
pub const HEADER_CLIENT_BUILD_NUMBER: &str = "X-Lcxbox-Build-Number";
/// HTTP request header carrying the client's `OperationSystemEnum` wire name.
pub const HEADER_CLIENT_OS: &str = "X-Lcxbox-Os";
/// HTTP/WS-upgrade response header carrying the host's main API version.
pub const HEADER_SERVER_API_VERSION: &str = "X-Lcxbox-Server-Api-Version";

/// Build and API information reported by a peer. Missing reports stay unknown.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, IntoParams, ToSchema)]
#[into_params(parameter_in = Query)]
pub struct VersionInfo {
    pub api_version: i32,
    pub build_number: i32,
    pub commit_hash: String,
    /// A reported debug marker; false is not proof of a release build.
    #[serde(default)]
    pub debug_build: bool,
}

/// Normalized client version tuple used for version admission and policy matching.
/// Kept distinct from audit-only environment metadata.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, ToSchema)]
pub struct ClientVersionReport {
    pub api_version: i32,
    pub build_number: i32,
    pub os: OperationSystemEnum,
}

impl ClientVersionReport {
    pub const fn from_version_info(version: &VersionInfo, os: OperationSystemEnum) -> Self {
        Self {
            api_version: version.api_version,
            build_number: version.build_number,
            os,
        }
    }
}

/// Signed cross-instance context forwarded from an edge node to the owning node
/// for Terminal and Exec-PTY WebSocket handshakes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForwardedClientVersionContext {
    pub client_version_report: Option<ClientVersionReport>,
    pub admitted_policy_revision: u64,
}

/// Strict parse error for query-string or HTTP-header version reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionParseError {
    MissingField(&'static str),
    DuplicateField(&'static str),
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    ConflictingSources(&'static str),
}

impl fmt::Display for VersionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "missing version field: {field}"),
            Self::DuplicateField(field) => write!(f, "duplicate version field: {field}"),
            Self::InvalidField { field, reason } => {
                write!(f, "invalid version field {field}: {reason}")
            }
            Self::ConflictingSources(detail) => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for VersionParseError {}

/// Shared admission rejection carrying the wire `DeskErrorCode` (`126` or `127`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionAdmissionRejection {
    pub code: DeskErrorCode,
    pub message: String,
}

impl VersionAdmissionRejection {
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: DeskErrorCode::CLIENT_VERSION_UNSUPPORTED,
            message: message.into(),
        }
    }

    pub fn rejected(message: impl Into<String>) -> Self {
        Self {
            code: DeskErrorCode::CLIENT_VERSION_REJECTED,
            message: message.into(),
        }
    }
}

fn parse_non_negative_i32(raw: &str, field: &'static str) -> Result<i32, VersionParseError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(VersionParseError::InvalidField {
            field,
            reason: "must be a non-negative integer",
        });
    }
    raw.parse::<i32>()
        .map_err(|_| VersionParseError::InvalidField {
            field,
            reason: "integer overflow",
        })
}

fn parse_bool_strict(raw: &str, field: &'static str) -> Result<bool, VersionParseError> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(VersionParseError::InvalidField {
            field,
            reason: "must be true or false",
        }),
    }
}

fn parse_os_wire_value(
    raw: &str,
    field: &'static str,
) -> Result<OperationSystemEnum, VersionParseError> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(VersionParseError::InvalidField {
            field,
            reason: "must be a non-empty trimmed OS string",
        });
    }
    Ok(match raw {
        "Windows" => OperationSystemEnum::Windows,
        "Linux" => OperationSystemEnum::Linux,
        "Mac" => OperationSystemEnum::Mac,
        "Android" => OperationSystemEnum::Android,
        "Ios" => OperationSystemEnum::Ios,
        "Web" => OperationSystemEnum::Web,
        _ => OperationSystemEnum::Other,
    })
}

fn single_header_str<'a>(
    headers: &'a HeaderMap,
    name: &'static str,
) -> Result<Option<&'a str>, VersionParseError> {
    let mut values = headers.get_all(name);
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(VersionParseError::DuplicateField(name));
    }
    let s = first
        .to_str()
        .map_err(|_| VersionParseError::InvalidField {
            field: name,
            reason: "must be valid ASCII/UTF-8",
        })?;
    Ok(Some(s))
}

/// Strictly parse `VersionInfo` from a raw `req.query_string()`.
///
/// Returns `Ok(None)` only when none of the `VersionInfo` keys are present.
/// Partial fields, duplicate keys, non-digits, overflows, and negative numbers
/// return `Err` instead of silently degrading to `None`.
pub fn parse_version_info_query(
    query_string: &str,
) -> Result<Option<VersionInfo>, VersionParseError> {
    if query_string.is_empty() {
        return Ok(None);
    }

    let mut api_version: Option<i32> = None;
    let mut build_number: Option<i32> = None;
    let mut commit_hash: Option<String> = None;
    let mut debug_build: Option<bool> = None;
    let mut any_seen = false;

    for (key, value) in url::form_urlencoded::parse(query_string.as_bytes()) {
        match key.as_ref() {
            "api_version" => {
                any_seen = true;
                if api_version.is_some() {
                    return Err(VersionParseError::DuplicateField("api_version"));
                }
                api_version = Some(parse_non_negative_i32(value.as_ref(), "api_version")?);
            }
            "build_number" => {
                any_seen = true;
                if build_number.is_some() {
                    return Err(VersionParseError::DuplicateField("build_number"));
                }
                build_number = Some(parse_non_negative_i32(value.as_ref(), "build_number")?);
            }
            "commit_hash" => {
                any_seen = true;
                if commit_hash.is_some() {
                    return Err(VersionParseError::DuplicateField("commit_hash"));
                }
                commit_hash = Some(value.into_owned());
            }
            "debug_build" => {
                any_seen = true;
                if debug_build.is_some() {
                    return Err(VersionParseError::DuplicateField("debug_build"));
                }
                debug_build = Some(parse_bool_strict(value.as_ref(), "debug_build")?);
            }
            _ => {}
        }
    }

    if !any_seen {
        return Ok(None);
    }

    Ok(Some(VersionInfo {
        api_version: api_version.ok_or(VersionParseError::MissingField("api_version"))?,
        build_number: build_number.ok_or(VersionParseError::MissingField("build_number"))?,
        commit_hash: commit_hash.ok_or(VersionParseError::MissingField("commit_hash"))?,
        debug_build: debug_build.unwrap_or(false),
    }))
}

/// Strictly parse optional `operation_system` from a raw `req.query_string()`.
pub fn parse_operation_system_query(
    query_string: &str,
) -> Result<Option<OperationSystemEnum>, VersionParseError> {
    if query_string.is_empty() {
        return Ok(None);
    }

    let mut os: Option<OperationSystemEnum> = None;
    for (key, value) in url::form_urlencoded::parse(query_string.as_bytes()) {
        if key.as_ref() == "operation_system" {
            if os.is_some() {
                return Err(VersionParseError::DuplicateField("operation_system"));
            }
            os = Some(parse_os_wire_value(value.as_ref(), "operation_system")?);
        }
    }
    Ok(os)
}

/// Strictly parse `ClientVersionReport` from HTTP `X-Lcxbox-*` headers.
///
/// Returns `Ok(None)` only when all three headers are completely absent.
/// Partial headers, duplicate headers, non-digits, overflows, and negative
/// numbers return `Err`.
pub fn parse_client_version_headers(
    headers: &HeaderMap,
) -> Result<Option<ClientVersionReport>, VersionParseError> {
    let api_raw = single_header_str(headers, HEADER_CLIENT_API_VERSION)?;
    let build_raw = single_header_str(headers, HEADER_CLIENT_BUILD_NUMBER)?;
    let os_raw = single_header_str(headers, HEADER_CLIENT_OS)?;

    match (api_raw, build_raw, os_raw) {
        (None, None, None) => Ok(None),
        (Some(api), Some(build), Some(os)) => Ok(Some(ClientVersionReport {
            api_version: parse_non_negative_i32(api, HEADER_CLIENT_API_VERSION)?,
            build_number: parse_non_negative_i32(build, HEADER_CLIENT_BUILD_NUMBER)?,
            os: parse_os_wire_value(os, HEADER_CLIENT_OS)?,
        })),
        (None, _, _) => Err(VersionParseError::MissingField(HEADER_CLIENT_API_VERSION)),
        (_, None, _) => Err(VersionParseError::MissingField(HEADER_CLIENT_BUILD_NUMBER)),
        (_, _, None) => Err(VersionParseError::MissingField(HEADER_CLIENT_OS)),
    }
}

/// Strictly parse WebSocket client version metadata from raw query string and
/// upgrade request headers.
pub fn parse_ws_version_info_and_report(
    query_string: &str,
    headers: &HeaderMap,
) -> Result<(Option<VersionInfo>, Option<ClientVersionReport>), VersionParseError> {
    let query_version = parse_version_info_query(query_string)?;
    let query_os = parse_operation_system_query(query_string)?;
    let header_report = parse_client_version_headers(headers)?;

    match (query_version, header_report) {
        (Some(vi), Some(hr)) => {
            let resolved_os = query_os.unwrap_or(hr.os);
            if vi.api_version != hr.api_version
                || vi.build_number != hr.build_number
                || resolved_os != hr.os
            {
                return Err(VersionParseError::ConflictingSources(
                    "query and header client version reports disagree",
                ));
            }
            let report = ClientVersionReport::from_version_info(&vi, resolved_os);
            Ok((Some(vi), Some(report)))
        }
        (Some(vi), None) => {
            let report = ClientVersionReport::from_version_info(
                &vi,
                query_os.unwrap_or(OperationSystemEnum::Other),
            );
            Ok((Some(vi), Some(report)))
        }
        (None, Some(hr)) => {
            if let Some(q_os) = query_os
                && q_os != hr.os
            {
                return Err(VersionParseError::ConflictingSources(
                    "query operation_system disagrees with header client os",
                ));
            }
            Ok((None, Some(hr)))
        }
        (None, None) => Ok((None, None)),
    }
}

/// Parse a raw `X-Lcxbox-Server-Api-Version` header value as a non-negative `i32`.
pub fn parse_server_api_version_str(raw: &str) -> Result<i32, VersionParseError> {
    parse_non_negative_i32(raw, HEADER_SERVER_API_VERSION)
}

/// Parse `X-Lcxbox-Server-Api-Version` from HTTP/WebSocket upgrade headers.
pub fn parse_server_api_version_header(
    headers: &HeaderMap,
) -> Result<Option<i32>, VersionParseError> {
    single_header_str(headers, HEADER_SERVER_API_VERSION)?
        .map(parse_server_api_version_str)
        .transpose()
}

/// Enforce the shared minimum client API version floor (`MIN_CLIENT_API_VERSION`).
pub fn check_minimum_client_version(
    role: RemoteDeskTypeEnum,
    report: Option<&ClientVersionReport>,
) -> Result<(), VersionAdmissionRejection> {
    check_minimum_client_version_with_floor(MIN_CLIENT_API_VERSION, role, report)
}

/// Enforce a minimum client API version floor against an optional report.
///
/// `Server` connections always require a version report. `Browser`/controller
/// connections with an omitted report are admitted for legacy compatibility only
/// when `min_client_api_version <= 1`.
pub fn check_minimum_client_version_with_floor(
    min_client_api_version: i32,
    role: RemoteDeskTypeEnum,
    report: Option<&ClientVersionReport>,
) -> Result<(), VersionAdmissionRejection> {
    match report {
        Some(report) if report.api_version < min_client_api_version => {
            Err(VersionAdmissionRejection::unsupported(format!(
                "Client API version {} is below minimum supported version {}",
                report.api_version, min_client_api_version
            )))
        }
        Some(_) => Ok(()),
        None => match role {
            RemoteDeskTypeEnum::Server => Err(VersionAdmissionRejection::unsupported(
                "Client API version is required for server connections",
            )),
            RemoteDeskTypeEnum::Browser => {
                if min_client_api_version <= 1 {
                    Ok(())
                } else {
                    Err(VersionAdmissionRejection::unsupported(format!(
                        "Client API version is required (minimum supported version: {min_client_api_version})"
                    )))
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header::{HeaderName, HeaderValue};

    #[test]
    fn query_parser_treats_completely_absent_version_as_none() {
        assert_eq!(parse_version_info_query("").unwrap(), None);
        assert_eq!(
            parse_version_info_query("probe=1&token=secret&operation_system=Web").unwrap(),
            None
        );
    }

    #[test]
    fn query_parser_preserves_zero_build_number_and_parses_debug_build() {
        let parsed = parse_version_info_query(
            "api_version=1&build_number=0&commit_hash=&remote_desk_type=browser",
        )
        .unwrap()
        .expect("version info");
        assert_eq!(
            parsed,
            VersionInfo {
                api_version: 1,
                build_number: 0,
                commit_hash: String::new(),
                debug_build: false,
            }
        );

        let parsed_debug = parse_version_info_query(
            "api_version=1&build_number=42&commit_hash=abc123&debug_build=true",
        )
        .unwrap()
        .expect("version info");
        assert!(parsed_debug.debug_build);
        assert_eq!(parsed_debug.build_number, 42);
    }

    #[test]
    fn query_parser_rejects_partial_duplicate_non_numeric_overflow_and_negative() {
        let invalid_cases = [
            "api_version=1",
            "build_number=0",
            "commit_hash=abc",
            "debug_build=true",
            "api_version=1&build_number=0",
            "api_version=1&api_version=1&build_number=0&commit_hash=abc",
            "api_version=1&build_number=0&build_number=1&commit_hash=abc",
            "api_version=1&build_number=0&commit_hash=a&commit_hash=b",
            "api_version=1&build_number=0&commit_hash=a&debug_build=true&debug_build=false",
            "api_version=abc&build_number=0&commit_hash=a",
            "api_version=1&build_number=xyz&commit_hash=a",
            "api_version=-1&build_number=0&commit_hash=a",
            "api_version=1&build_number=-5&commit_hash=a",
            "api_version=+1&build_number=0&commit_hash=a",
            "api_version=999999999999999&build_number=0&commit_hash=a",
            "api_version=1&build_number=999999999999999&commit_hash=a",
            "api_version=1&build_number=0&commit_hash=a&debug_build=1",
        ];
        for raw in invalid_cases {
            assert!(
                parse_version_info_query(raw).is_err(),
                "expected query `{raw}` to fail strict parsing"
            );
        }
    }

    #[test]
    fn header_parser_handles_absent_valid_and_invalid_inputs() {
        let empty = HeaderMap::new();
        assert_eq!(parse_client_version_headers(&empty).unwrap(), None);

        let mut valid = HeaderMap::new();
        valid.insert(
            HeaderName::from_static("x-lcxbox-api-version"),
            HeaderValue::from_static("1"),
        );
        valid.insert(
            HeaderName::from_static("x-lcxbox-build-number"),
            HeaderValue::from_static("0"),
        );
        valid.insert(
            HeaderName::from_static("x-lcxbox-os"),
            HeaderValue::from_static("Android"),
        );
        assert_eq!(
            parse_client_version_headers(&valid).unwrap(),
            Some(ClientVersionReport {
                api_version: 1,
                build_number: 0,
                os: OperationSystemEnum::Android,
            })
        );

        let mut partial = HeaderMap::new();
        partial.insert(
            HeaderName::from_static("x-lcxbox-api-version"),
            HeaderValue::from_static("1"),
        );
        assert!(matches!(
            parse_client_version_headers(&partial),
            Err(VersionParseError::MissingField(HEADER_CLIENT_BUILD_NUMBER))
        ));

        let mut duplicate = valid.clone();
        duplicate.append(
            HeaderName::from_static("x-lcxbox-api-version"),
            HeaderValue::from_static("1"),
        );
        assert!(matches!(
            parse_client_version_headers(&duplicate),
            Err(VersionParseError::DuplicateField(HEADER_CLIENT_API_VERSION))
        ));

        let mut negative = valid.clone();
        negative.insert(
            HeaderName::from_static("x-lcxbox-build-number"),
            HeaderValue::from_static("-1"),
        );
        assert!(parse_client_version_headers(&negative).is_err());

        let mut overflow = valid.clone();
        overflow.insert(
            HeaderName::from_static("x-lcxbox-api-version"),
            HeaderValue::from_static("99999999999999"),
        );
        assert!(parse_client_version_headers(&overflow).is_err());

        let mut empty_os = valid;
        empty_os.insert(
            HeaderName::from_static("x-lcxbox-os"),
            HeaderValue::from_static(""),
        );
        assert!(parse_client_version_headers(&empty_os).is_err());
    }

    #[test]
    fn ws_version_parser_reconciles_query_and_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-lcxbox-api-version"),
            HeaderValue::from_static("1"),
        );
        headers.insert(
            HeaderName::from_static("x-lcxbox-build-number"),
            HeaderValue::from_static("0"),
        );
        headers.insert(
            HeaderName::from_static("x-lcxbox-os"),
            HeaderValue::from_static("Ios"),
        );

        let (vi, report) = parse_ws_version_info_and_report("", &headers).unwrap();
        assert!(vi.is_none());
        assert_eq!(
            report,
            Some(ClientVersionReport {
                api_version: 1,
                build_number: 0,
                os: OperationSystemEnum::Ios,
            })
        );

        let (vi, report) = parse_ws_version_info_and_report(
            "api_version=1&build_number=0&commit_hash=abc&operation_system=Ios",
            &headers,
        )
        .unwrap();
        assert!(vi.is_some());
        assert_eq!(report.unwrap().os, OperationSystemEnum::Ios);

        assert!(
            parse_ws_version_info_and_report(
                "api_version=1&build_number=2&commit_hash=abc&operation_system=Ios",
                &headers,
            )
            .is_err()
        );
    }

    #[test]
    fn server_api_version_header_parses_strictly() {
        let empty = HeaderMap::new();
        assert_eq!(parse_server_api_version_header(&empty).unwrap(), None);

        let mut valid = HeaderMap::new();
        valid.insert(
            HeaderName::from_static("x-lcxbox-server-api-version"),
            HeaderValue::from_static("1"),
        );
        assert_eq!(parse_server_api_version_header(&valid).unwrap(), Some(1));

        let mut bad = HeaderMap::new();
        bad.insert(
            HeaderName::from_static("x-lcxbox-server-api-version"),
            HeaderValue::from_static("-1"),
        );
        assert!(parse_server_api_version_header(&bad).is_err());
    }

    #[test]
    fn minimum_client_version_checks_both_roles_and_floors() {
        let v0 = ClientVersionReport {
            api_version: 0,
            build_number: 1,
            os: OperationSystemEnum::Web,
        };
        let v1 = ClientVersionReport {
            api_version: 1,
            build_number: 0,
            os: OperationSystemEnum::Web,
        };

        assert!(check_minimum_client_version(RemoteDeskTypeEnum::Browser, None).is_ok());
        assert_eq!(
            check_minimum_client_version(RemoteDeskTypeEnum::Server, None)
                .unwrap_err()
                .code,
            DeskErrorCode::CLIENT_VERSION_UNSUPPORTED
        );
        assert_eq!(
            check_minimum_client_version(RemoteDeskTypeEnum::Browser, Some(&v0))
                .unwrap_err()
                .code,
            DeskErrorCode::CLIENT_VERSION_UNSUPPORTED
        );
        assert!(check_minimum_client_version(RemoteDeskTypeEnum::Browser, Some(&v1)).is_ok());
        assert!(check_minimum_client_version(RemoteDeskTypeEnum::Server, Some(&v1)).is_ok());

        // When floor moves above 1, omitted controller reports are rejected too.
        assert_eq!(
            check_minimum_client_version_with_floor(2, RemoteDeskTypeEnum::Browser, None)
                .unwrap_err()
                .code,
            DeskErrorCode::CLIENT_VERSION_UNSUPPORTED
        );
        assert_eq!(
            check_minimum_client_version_with_floor(2, RemoteDeskTypeEnum::Browser, Some(&v1))
                .unwrap_err()
                .code,
            DeskErrorCode::CLIENT_VERSION_UNSUPPORTED
        );
    }
}
