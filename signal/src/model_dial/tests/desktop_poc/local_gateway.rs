use super::{WireProtocol, browser};
use crate::gateway_profiles::NormalizedBaseUrl;
use desk_utils::host_data_paths::{HostDataPaths, HostDataScope};

#[derive(serde::Deserialize)]
struct UserSettings {
    ai_gateway: Gateway,
}

// Project only the active main gateway. Unrelated host settings may use a different schema.
#[derive(serde::Deserialize)]
struct Gateway {
    base_url: String,
    wire_protocol: WireProtocol,
    model: String,
    supports_image_input: bool,
    api_key: String,
}

fn official_key(gateway: Gateway) -> Result<String, &'static str> {
    let url = NormalizedBaseUrl::parse(&gateway.base_url).ok();
    if !matches!(
        url.as_ref().map(NormalizedBaseUrl::as_str),
        Some("https://api.deepseek.com" | "https://api.deepseek.com/v1")
    ) || gateway.wire_protocol != WireProtocol::OpenAiChatCompletions
        || !gateway.supports_image_input
        || !matches!(
            gateway.model.as_str(),
            "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp"
        )
    {
        return Err("OSS 主网关需启用 DeepSeek 官方 Flash 图文模型和 Chat Completions");
    }
    if gateway.api_key.trim().is_empty() {
        return Err("OSS 主网关未配置密钥");
    }
    Ok(gateway.api_key)
}

async fn load_key(path: &std::path::Path) -> Result<String, &'static str> {
    let contents = tokio::fs::read_to_string(path)
        .await
        .map_err(|_| "无法读取 OSS 用户配置")?;
    // TOML diagnostics can contain the source line, including credentials.
    let config = toml::from_str::<UserSettings>(&contents).map_err(|_| "无法解析 OSS 用户配置")?;
    official_key(config.ai_gateway)
}

#[actix_web::test]
#[ignore = "explicit local OSS browser laboratory"]
async fn desktop_poc_local_oss_server() -> Result<(), &'static str> {
    if std::env::var("LAD_DESKTOP_POC").as_deref() != Ok("local-oss") {
        return Err("请使用 local-oss 实验入口");
    }
    let paths = HostDataPaths::resolve(HostDataScope::User, None)
        .map_err(|_| "找不到 OSS 当前用户配置目录")?;
    let key = load_key(paths.config_file()).await?;
    browser::run_server(Some(key)).await;
    Ok(())
}

const FIXTURE: &str = r#"
[ai_gateway]
base_url = "https://api.deepseek.com/v1/"
model = "deepseek-v4-flash"
wire_protocol = "open_ai_chat_completions"
supports_image_input = true
api_key = "fixture-key"
[approval_gateway]
api_key = "other-value"
[oss_config_metadata]
unrelated_field = true
"#;

#[actix_web::test]
async fn desktop_poc_reads_user_gateway_without_rewriting_or_logging_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    assert!(load_key(&path).await.is_err());
    assert!(!path.exists());
    let source = FIXTURE;
    tokio::fs::write(&path, source).await.unwrap();
    assert_eq!(load_key(&path).await.unwrap(), "fixture-key");
    assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), source);
    tokio::fs::write(&path, FIXTURE.replace("api_key = \"fixture-key\"", ""))
        .await
        .unwrap();
    assert!(load_key(&path).await.is_err());
    tokio::fs::write(&path, "[ai_gateway]\napi_key = 'private-value")
        .await
        .unwrap();
    assert_eq!(load_key(&path).await.unwrap_err(), "无法解析 OSS 用户配置");
}

#[test]
fn desktop_poc_rejects_alternate_destinations_and_ineligible_models() {
    let fixture = || toml::from_str::<UserSettings>(FIXTURE).unwrap().ai_gateway;
    for url in [
        "http://api.deepseek.com",
        "https://api.deepseek.com.example.org",
        "https://example.org@api.deepseek.com",
        "https://api.deepseek.com:8080",
        "https://api.deepseek.com/proxy",
        "https://api.deepseek.com?key=1",
        "https://api.deepseek.com/#fragment",
    ] {
        assert!(
            official_key(Gateway {
                base_url: url.into(),
                ..fixture()
            })
            .is_err()
        );
    }
    for config in [
        Gateway {
            api_key: String::new(),
            ..fixture()
        },
        Gateway {
            supports_image_input: false,
            ..fixture()
        },
        Gateway {
            model: "deepseek-v4-pro".into(),
            ..fixture()
        },
        Gateway {
            wire_protocol: WireProtocol::AnthropicMessages,
            ..fixture()
        },
    ] {
        assert!(official_key(config).is_err());
    }
}
