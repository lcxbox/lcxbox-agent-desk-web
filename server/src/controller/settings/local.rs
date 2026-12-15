use super::*;
use crate::error::DeskError;
use crate::model::settings::StartupMode;
use actix_web::patch;
use desk_turn::model::TurnInterface;
pub(crate) fn has_host(mode: &StartupMode) -> bool {
    matches!(
        mode,
        StartupMode::Default | StartupMode::DeskServer | StartupMode::ServiceDaemon
    )
}
pub(crate) fn applicable(condition: bool) -> Result<(), DeskError> {
    if !condition {
        return DeskError::custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Setting unavailable in this startup mode",
        );
    }
    Ok(())
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct SystemView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_ipv6: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_addr_ipv4: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_addr_ipv6: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_access_indicator_enabled: Option<bool>,
    pub display_name: Option<String>,
    pub auto_start: Option<bool>,
    pub auto_start_supported: bool,
    pub system_managed_start: bool,
}
impl SystemView {
    fn read(s: &Settings) -> Self {
        let mode = &s.args.startup_mode;
        let listener = matches!(
            mode,
            StartupMode::Default | StartupMode::DeskServer | StartupMode::Signaling
        );
        let start = matches!(mode, StartupMode::Default);
        let host = has_host(mode);
        let sys = &s.system;
        Self {
            port: listener.then_some(sys.port),
            enable_ipv6: listener.then_some(sys.enable_ipv6),
            listen_addr_ipv4: listener.then(|| sys.listen_addr_ipv4.clone()),
            listen_addr_ipv6: listener.then(|| sys.listen_addr_ipv6.clone()),
            host_access_indicator_enabled: host.then_some(sys.host_access_indicator_enabled),
            display_name: host.then(|| s.desk.display_name.clone()).flatten(),
            auto_start: start.then_some(sys.auto_start).flatten(),
            auto_start_supported: start,
            system_managed_start: cfg!(target_os = "macos"),
        }
    }
    async fn with_os(self) -> Result<Self, DeskError> {
        #[cfg(target_os = "macos")]
        if self.auto_start_supported {
            return Ok(Self {
                auto_start: Some(
                    tokio::task::spawn_blocking(crate::macos_agent::is_configured).await?,
                ),
                ..self
            });
        }
        Ok(self)
    }
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SystemPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u16, required=false)]
    pub port: Option<u16>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub enable_ipv6: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=String, required=false)]
    pub listen_addr_ipv4: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=String, required=false)]
    pub listen_addr_ipv6: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<bool>, required=false)]
    pub auto_start: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub display_name: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub host_access_indicator_enabled: Option<bool>,
}

impl SystemPatch {
    fn apply(self, s: &mut Settings) -> Result<(), DeskError> {
        let mode = &s.args.startup_mode;
        if self.port.is_some()
            || self.enable_ipv6.is_some()
            || self.listen_addr_ipv4.is_some()
            || self.listen_addr_ipv6.is_some()
        {
            applicable(matches!(
                mode,
                StartupMode::Default | StartupMode::Signaling | StartupMode::DeskServer
            ))?;
        }
        if self.display_name.is_some() || self.host_access_indicator_enabled.is_some() {
            applicable(has_host(mode))?;
        }
        if self.port == Some(0) {
            return DeskError::custom_error(DeskErrorCode::INVALID_PARAMS, "Invalid port");
        }
        if let Some(start) = self.auto_start {
            applicable(matches!(mode, StartupMode::Default))?;
            if let Some(enable) = start {
                update_auto_start_status(enable, s.paths().explicit_config_file()).map_err(
                    |e| {
                        DeskError::new_custom_error(DeskErrorCode::AUTO_START_ERROR, &e.to_string())
                    },
                )?;
            } else if cfg!(target_os = "macos") {
                return DeskError::custom_error(
                    DeskErrorCode::INVALID_PARAMS,
                    "LaunchAgent requires an explicit state",
                );
            }
            if !cfg!(target_os = "macos") {
                s.system.auto_start = start;
            }
        }
        if let Some(name) = self.display_name {
            s.desk.display_name = name.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        }
        if let Some(v) = self.port {
            s.system.port = v;
        }
        if let Some(v) = self.listen_addr_ipv4 {
            s.system.listen_addr_ipv4 = v;
        }
        if let Some(v) = self.listen_addr_ipv6 {
            s.system.listen_addr_ipv6 = v;
        }
        if let Some(v) = self.host_access_indicator_enabled {
            s.system.host_access_indicator_enabled = v;
        }
        if let Some(v) = self.enable_ipv6 {
            s.system.enable_ipv6 = v;
        }
        Ok(())
    }
}
#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<SystemView>)))]
#[get("/settings")]
pub async fn query_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let view = SystemView::read(&*settings.read().await);
    Ok(ok(view.with_os().await?))
}
fn ok<T: Serialize + ToSchema>(view: T) -> HttpResponse {
    HttpResponse::Ok().json(RestResponse::succeed_with_data(view))
}
#[utoipa::path(tag="Settings",request_body=SystemPatch,responses((status=200,body=RestResponse<SystemView>)))]
#[patch("/settings")]
pub async fn update_settings(
    body: web::Json<SystemPatch>,
    coordinator: web::Data<SettingsCoordinator>,
    hub: Option<web::Data<Option<Arc<HostControlHub>>>>,
) -> Result<HttpResponse, DeskError> {
    let change = body.into_inner();
    let indicator = change.host_access_indicator_enabled;
    let (_, view) = coordinator
        .commit_and_read(
            move |s| change.apply(s),
            move |s| {
                if let Some(value) = indicator
                    && let Some(hub) = hub.as_ref().and_then(|h| h.get_ref().as_ref())
                {
                    hub.host_activity().set_indicator_enabled(value);
                }
                SystemView::read(s)
            },
        )
        .await?;
    Ok(ok(view.with_os().await?))
}
#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<String>)))]
#[get("/settings/signal-token")]
pub async fn query_signal_token(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    applicable(crate::startup_mode_has_signal_db(&s.args.startup_mode))?;
    Ok(HttpResponse::Ok()
        .insert_header(("Cache-Control", "no-store"))
        .json(RestResponse::succeed_with_data(
            s.system.local_signaling_token.clone().unwrap_or_default(),
        )))
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct OutboundView {
    pub signaling_url: Option<String>,
    pub manager_url: Option<String>,
    pub signaling_token_configured: bool,
    pub manager_token_configured: bool,
    pub manager_enabled: Option<bool>,
    pub require_secure_signaling: bool,
    pub manager_revision: String,
    pub signaling_revision: String,
}
impl OutboundView {
    fn read(s: &Settings) -> Self {
        let sys = &s.system;
        Self {
            signaling_url: sys.signaling_url.clone(),
            manager_url: sys.manager_url.clone(),
            signaling_token_configured: sys.signaling_token.as_ref().is_some_and(|s| !s.is_empty()),
            manager_token_configured: sys
                .manager_api_token
                .as_ref()
                .is_some_and(|s| !s.is_empty()),
            manager_enabled: sys.manager_enabled,
            require_secure_signaling: sys.require_secure_signaling,
            manager_revision: s.outbound_versions.revision(true),
            signaling_revision: s.outbound_versions.revision(false),
        }
    }
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpstreamPatch {
    pub expected_revision: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub url: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<String>, required=false)]
    pub token: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub confirm_reuse: Option<bool>,
}

#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OutboundPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=UpstreamPatch, required=false)]
    pub manager: Option<UpstreamPatch>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=UpstreamPatch, required=false)]
    pub signaling: Option<UpstreamPatch>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::nullable"
    )]
    #[schema(value_type=Option<bool>, required=false)]
    pub manager_enabled: Option<Option<bool>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub require_secure_signaling: Option<bool>,
}

impl UpstreamPatch {
    fn apply(
        self,
        url: &mut Option<String>,
        token: &mut Option<String>,
    ) -> Result<bool, DeskError> {
        let old = (&*url, &*token);
        let new_url = self
            .url
            .unwrap_or_else(|| url.clone())
            .map(|u| u.trim().to_string())
            .filter(|v| !v.is_empty());
        if new_url != *url
            && token.is_some()
            && self.token.is_none()
            && self.confirm_reuse != Some(true)
        {
            return DeskError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "Confirm retaining the saved token for the new address",
            );
        }
        let new_token = self
            .token
            .unwrap_or_else(|| token.clone())
            .filter(|v| !v.is_empty());
        let changed = old != (&new_url, &new_token);
        *url = new_url;
        *token = new_token;
        Ok(changed)
    }
}
impl OutboundPatch {
    fn apply(self, s: &mut Settings) -> Result<(), DeskError> {
        applicable(has_host(&s.args.startup_mode))?;
        if self.manager_enabled.is_some() && self.manager.is_none() {
            return DeskError::custom_error(
                DeskErrorCode::INVALID_PARAMS,
                "Manager revision required",
            );
        }
        for (change, manager) in [(&self.manager, true), (&self.signaling, false)] {
            if let Some(p) = change
                && p.expected_revision != s.outbound_versions.revision(manager)
            {
                return DeskError::custom_error(
                    DeskErrorCode::REVISION_CONFLICT,
                    "Connection changed",
                );
            }
        }
        let sys = &mut s.system;
        if let Some(p) = self.manager {
            let changed = p.apply(&mut sys.manager_url, &mut sys.manager_api_token)?;
            let enabled = self.manager_enabled.unwrap_or(sys.manager_enabled);
            if changed || enabled != sys.manager_enabled {
                s.outbound_versions.manager += 1;
            }
            sys.manager_enabled = enabled;
        }
        if let Some(p) = self.signaling
            && p.apply(&mut sys.signaling_url, &mut sys.signaling_token)?
        {
            s.outbound_versions.signaling += 1;
        }
        if let Some(v) = self.require_secure_signaling {
            sys.require_secure_signaling = v;
        }
        Ok(())
    }
}
#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<OutboundView>)))]
#[get("/settings/outbound")]
pub async fn query_outbound(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    applicable(has_host(&s.args.startup_mode))?;
    Ok(ok(OutboundView::read(&s)))
}
#[utoipa::path(tag="Settings",request_body=OutboundPatch,responses((status=200,body=RestResponse<OutboundView>)))]
#[patch("/settings/outbound")]
pub async fn update_outbound(
    body: web::Json<OutboundPatch>,
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<SettingsCoordinator>,
    gate: web::Data<Arc<ManagerLinkGate>>,
) -> Result<HttpResponse, DeskError> {
    let change = body.into_inner();
    let result = coordinator
        .commit_and_read(
            move |s| change.apply(s),
            move |s| {
                gate.set(manager_link_should_connect(
                    &s.system.manager_url,
                    &s.system.manager_api_token,
                    s.system.manager_enabled,
                ));
                OutboundView::read(s)
            },
        )
        .await;
    match result {
        Ok((_, view)) => Ok(ok(view)),
        Err(e) if e.to_error_code() == DeskErrorCode::REVISION_CONFLICT => Ok(HttpResponse::Ok()
            .json(RestResponse::failed_with_data(
                DeskErrorCode::REVISION_CONFLICT,
                Some("Connection changed".into()),
                Some(OutboundView::read(&*settings.read().await)),
            ))),
        Err(e) => Err(e),
    }
}
#[derive(Serialize, Deserialize, ToSchema)]
pub struct TurnView {
    pub realm: String,
    pub interfaces: Vec<TurnInterface>,
    pub enable_turn: bool,
    pub relay_min_port: u16,
    pub relay_max_port: u16,
}
impl TurnView {
    fn read(s: &Settings) -> Self {
        Self {
            realm: s.turn.realm.clone(),
            interfaces: s.turn.interfaces.clone(),
            enable_turn: s.turn.enable_turn,
            relay_min_port: s.turn.relay_min_port,
            relay_max_port: s.turn.relay_max_port,
        }
    }
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TurnPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=String, required=false)]
    pub realm: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=Vec<TurnInterface>, required=false)]
    pub interfaces: Option<Vec<TurnInterface>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub enable_turn: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u16, required=false)]
    pub relay_min_port: Option<u16>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u16, required=false)]
    pub relay_max_port: Option<u16>,
}

#[utoipa::path(tag="Turn",responses((status=200,body=RestResponse<TurnView>)))]
#[get("/settings/turn")]
pub async fn query_turn_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    applicable(crate::service::turn_lifecycle::mode_hosts_turn(
        &s.args.startup_mode,
    ))?;
    Ok(ok(TurnView::read(&s)))
}
#[utoipa::path(tag="Turn",request_body=TurnPatch,responses((status=200,body=RestResponse<TurnView>)))]
#[patch("/settings/turn")]
pub async fn update_turn_settings(
    body: web::Json<TurnPatch>,
    coordinator: web::Data<SettingsCoordinator>,
    control: Option<web::Data<TurnRuntimeControl>>,
) -> Result<HttpResponse, DeskError> {
    let p = body.into_inner();
    let (_, view) = coordinator
        .commit_and_read(
            move |s| {
                applicable(crate::service::turn_lifecycle::mode_hosts_turn(
                    &s.args.startup_mode,
                ))?;
                if let Some(value) = p.realm {
                    s.turn.realm = value;
                }
                if let Some(value) = p.interfaces {
                    s.turn.interfaces = value;
                }
                if let Some(value) = p.enable_turn {
                    s.turn.enable_turn = value;
                }
                if let Some(value) = p.relay_min_port {
                    s.turn.relay_min_port = value;
                }
                if let Some(value) = p.relay_max_port {
                    s.turn.relay_max_port = value;
                }
                if s.turn.relay_min_port > s.turn.relay_max_port {
                    return DeskError::custom_error(
                        DeskErrorCode::INVALID_PARAMS,
                        "Invalid relay port range",
                    );
                }
                Ok(())
            },
            move |s| {
                if let Some(c) = control {
                    c.apply(&s.turn);
                }
                TurnView::read(s)
            },
        )
        .await?;
    Ok(ok(view))
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct LogView {
    pub log_level: String,
    pub traceback: bool,
    pub log_retention_days: u32,
    pub log_cleanup_threshold_percent: u8,
    pub log_cleanup_interval_hours: u32,
}
impl LogView {
    fn read(s: &Settings) -> Self {
        Self {
            log_level: s.log.log_level.clone(),
            traceback: s.log.traceback,
            log_retention_days: s.log.log_retention_days,
            log_cleanup_threshold_percent: s.log.log_cleanup_threshold_percent,
            log_cleanup_interval_hours: s.log.log_cleanup_interval_hours,
        }
    }
}
#[derive(Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LogPatch {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=String, required=false)]
    pub log_level: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=bool, required=false)]
    pub traceback: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u32, required=false)]
    pub log_retention_days: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u8, required=false)]
    pub log_cleanup_threshold_percent: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "desk_utils::patch::value"
    )]
    #[schema(value_type=u32, required=false)]
    pub log_cleanup_interval_hours: Option<u32>,
}

#[utoipa::path(tag="Log",responses((status=200,body=RestResponse<LogView>)))]
#[get("/settings/log")]
pub async fn query_log_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    Ok(ok(LogView::read(&s)))
}
#[utoipa::path(tag="Log",request_body=LogPatch,responses((status=200,body=RestResponse<LogView>)))]
#[patch("/settings/log")]
pub async fn update_log_settings(
    body: web::Json<LogPatch>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    let p = body.into_inner();
    let (_, view) = coordinator
        .commit_and_read(
            move |s| {
                if let Some(value) = p.log_level {
                    if !matches!(
                        value.as_str(),
                        "trace" | "debug" | "info" | "warn" | "error"
                    ) {
                        return DeskError::custom_error(
                            DeskErrorCode::INVALID_PARAMS,
                            "Invalid log level",
                        );
                    }
                    s.log.log_level = value;
                }
                if let Some(value) = p.traceback {
                    s.log.traceback = value;
                }
                if let Some(value) = p.log_retention_days {
                    s.log.log_retention_days = value;
                }
                if let Some(value) = p.log_cleanup_threshold_percent {
                    if !(1..=100).contains(&value) {
                        return DeskError::custom_error(
                            DeskErrorCode::INVALID_PARAMS,
                            "Invalid cleanup threshold",
                        );
                    }
                    s.log.log_cleanup_threshold_percent = value;
                }
                if let Some(value) = p.log_cleanup_interval_hours {
                    s.log.log_cleanup_interval_hours = value;
                }
                Ok(())
            },
            LogView::read,
        )
        .await?;
    Ok(ok(view))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn revisions_are_scoped_and_stale_credentials_cannot_be_combined() {
        let mut s = Settings::default();
        s.system.manager_url = Some("wss://one.example".into());
        s.system.manager_api_token = Some("old-secret".into());
        let before = OutboundView::read(&s);
        assert_ne!(before.manager_revision, before.signaling_revision);
        let apply = |s: &mut Settings, body| from_value::<OutboundPatch>(body).unwrap().apply(s);
        for revision in [&before.signaling_revision, "previous-boot:0"] {
            assert!(
                apply(
                    &mut s,
                    json!({"manager":{"expected_revision":revision,"token":"untrusted"}})
                )
                .is_err()
            );
        }
        let stale = before.manager_revision;
        assert!(
            apply(
                &mut s,
                json!({"manager":{"expected_revision":stale,"url":"wss://two.example"}})
            )
            .is_err()
        );
        apply(&mut s,json!({"manager":{"expected_revision":stale,"url":"wss://two.example","confirm_reuse":true},"manager_enabled":false})).unwrap();
        assert_eq!(s.outbound_versions.manager, 1);
        assert!(
            apply(
                &mut s,
                json!({"manager":{"expected_revision":stale,"token":"stale-secret"}})
            )
            .is_err()
        );
        assert_eq!(s.system.manager_api_token.as_deref(), Some("old-secret"));
        let current = OutboundView::read(&s);
        apply(
            &mut s,
            json!({"manager":{"expected_revision":current.manager_revision,"token":"new-secret"}}),
        )
        .unwrap();
        assert!(apply(&mut s,json!({"manager":{"expected_revision":current.manager_revision,"url":"wss://one.example","confirm_reuse":true}})).is_err());
        apply(&mut s,json!({"signaling":{"expected_revision":before.signaling_revision,"url":"wss://signal.example"}})).unwrap();
        assert_eq!(s.system.manager_url.as_deref(), Some("wss://two.example"));
        let after = OutboundView::read(&s);
        assert!(!serde_json::to_string(&after).unwrap().contains("secret"));
        apply(
            &mut s,
            json!({"manager":{"expected_revision":after.manager_revision},"manager_enabled":false}),
        )
        .unwrap();
        assert_eq!(s.outbound_versions.manager, 2);
        apply(&mut s,json!({"manager":{"expected_revision":after.manager_revision,"token":null},"manager_enabled":null})).unwrap();
        assert_eq!(s.outbound_versions.manager, 3);
        assert_eq!(s.system.manager_api_token, None);
        assert_eq!(s.system.manager_enabled, None);
    }

    #[test]
    fn system_patch_keeps_other_sections_and_rejects_unavailable_fields() {
        let mut s = Settings::default();
        s.system.worker_heartbeat_timeout_secs = Some(9_007_199_254_740_993);
        s.system.manager_api_token = Some("private".into());
        s.args.startup_mode = StartupMode::Signaling;
        let view = to_value(SystemView::read(&s)).unwrap();
        assert!(view.get("manager_api_token").is_none());
        assert!(view.get("host_access_indicator_enabled").is_none());
        let apply = |s: &mut Settings, body| from_value::<SystemPatch>(body).unwrap().apply(s);
        assert!(apply(&mut s, json!({"display_name":"wrong mode"})).is_err());
        assert!(apply(&mut s, json!({"auto_start":null})).is_err());
        assert!(from_value::<SystemPatch>(json!({"port":null})).is_err());
        assert!(from_value::<SystemPatch>(json!({"manager_api_token":null})).is_err());
        assert!(from_value::<TurnPatch>(json!({"static_auth_secret":"bad"})).is_err());
        apply(&mut s, json!({"port":8789})).unwrap();
        s.args.startup_mode = StartupMode::ServiceDaemon;
        assert!(apply(&mut s, json!({"port":7900})).is_err());
        assert_eq!(s.system.port, 8789);
        assert_eq!(s.system.manager_api_token.as_deref(), Some("private"));
        assert_eq!(
            s.system.worker_heartbeat_timeout_secs,
            Some(9_007_199_254_740_993)
        );
    }
}
