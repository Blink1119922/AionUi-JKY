use std::time::Duration;

use base64::Engine;
use reqwest::Client;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::debug;
use uuid::Uuid;

use crate::constants::{WEIXIN_API_TIMEOUT, WEIXIN_POLL_TIMEOUT};
use crate::error::ChannelError;

use super::types::{
    GetUpdatesRequest, GetUpdatesResponse, ILinkResponse, ITEM_TYPE_TEXT, QrCodeData, QrCodeStatusData,
    SendMessageItem, SendMessageMsg, SendMessageRequest, SendTextItem,
};

/// HTTP client for the WeChat iLink Bot API.
pub(crate) struct WeixinApi {
    client: Client,
    base_url: String,
    bot_token: String,
    wechat_uin: String,
}

impl WeixinApi {
    pub fn new(client: Client, base_url: &str, bot_token: &str) -> Self {
        let base = base_url.trim_end_matches('/');

        let mut uin_bytes = [0u8; 4];
        getrandom::getrandom(&mut uin_bytes).expect("RNG failure");
        let wechat_uin = base64::engine::general_purpose::STANDARD.encode(uin_bytes);

        Self {
            client,
            base_url: base.to_string(),
            bot_token: bot_token.to_string(),
            wechat_uin,
        }
    }

    #[cfg(test)]
    pub fn bot_token(&self) -> &str {
        &self.bot_token
    }

    #[cfg(test)]
    pub fn wechat_uin(&self) -> &str {
        &self.wechat_uin
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn post(&self, endpoint: &str, body: &impl Serialize, timeout: Duration) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/{}", self.base_url, endpoint))
            .header("Content-Type", "application/json")
            .header("AuthorizationType", "ilink_bot_token")
            .header("Authorization", format!("Bearer {}", self.bot_token))
            .header("X-WECHAT-UIN", &self.wechat_uin)
            .timeout(timeout)
            .json(body)
    }

    async fn authenticated_post<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        body: &impl Serialize,
        timeout: Duration,
    ) -> Result<T, ChannelError> {
        let resp = self
            .post(endpoint, body, timeout)
            .send()
            .await
            .map_err(|_| ChannelError::PlatformApi(format!("{endpoint} request failed")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(ChannelError::PlatformApi(format!("{endpoint} HTTP {status}")));
        }

        resp.json()
            .await
            .map_err(|_| ChannelError::PlatformApi(format!("{endpoint} parse failed")))
    }

    async fn ilink_get<T: DeserializeOwned>(&self, endpoint: &str, query: &[(&str, &str)]) -> Result<T, ChannelError> {
        let url = format!("{}/{}", self.base_url, endpoint);

        let resp = self
            .client
            .get(&url)
            .header("iLink-App-ClientVersion", "1")
            .query(query)
            .send()
            .await
            .map_err(|_| ChannelError::PlatformApi(format!("{endpoint} request failed")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(ChannelError::PlatformApi(format!("{endpoint} HTTP {status}")));
        }

        resp.json()
            .await
            .map_err(|_| ChannelError::PlatformApi(format!("{endpoint} parse failed")))
    }

    // -----------------------------------------------------------------------
    // QR code login
    // -----------------------------------------------------------------------

    /// Fetch a QR code for bot login.
    ///
    /// `GET /ilink/bot/get_bot_qrcode?bot_type=3`
    pub async fn get_bot_qrcode(&self) -> Result<QrCodeData, ChannelError> {
        debug!("Fetching WeChat QR code");

        // Try direct response first, then wrapped
        let result: Result<QrCodeData, _> = self.ilink_get("ilink/bot/get_bot_qrcode", &[("bot_type", "3")]).await;

        match result {
            Ok(data) if data.qrcode.is_some() => Ok(data),
            _ => {
                let wrapped: ILinkResponse<QrCodeData> =
                    self.ilink_get("ilink/bot/get_bot_qrcode", &[("bot_type", "3")]).await?;
                wrapped
                    .data
                    .ok_or_else(|| ChannelError::PlatformApi("get_bot_qrcode returned no data".into()))
            }
        }
    }

    /// Check the status of a QR code scan.
    ///
    /// `GET /ilink/bot/get_qrcode_status?qrcode=<ticket>`
    pub async fn get_qrcode_status(&self, qrcode: &str) -> Result<QrCodeStatusData, ChannelError> {
        // Try direct response first, then wrapped
        let result: Result<QrCodeStatusData, _> = self
            .ilink_get("ilink/bot/get_qrcode_status", &[("qrcode", qrcode)])
            .await;

        match result {
            Ok(data) if data.status.is_some() => Ok(data),
            _ => {
                let wrapped: ILinkResponse<QrCodeStatusData> = self
                    .ilink_get("ilink/bot/get_qrcode_status", &[("qrcode", qrcode)])
                    .await?;
                wrapped
                    .data
                    .ok_or_else(|| ChannelError::PlatformApi("get_qrcode_status returned no data".into()))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Long-polling
    // -----------------------------------------------------------------------

    /// Long-poll for new updates using buffer-based protocol.
    ///
    /// `POST /ilink/bot/getupdates`
    pub async fn get_updates(&self, buf: &str) -> Result<GetUpdatesResponse, ChannelError> {
        let body = GetUpdatesRequest {
            get_updates_buf: buf.to_string(),
            base_info: serde_json::json!({}),
        };

        let timeout = WEIXIN_POLL_TIMEOUT + Duration::from_secs(10);

        self.authenticated_post("ilink/bot/getupdates", &body, timeout).await
    }

    // -----------------------------------------------------------------------
    // Send message
    // -----------------------------------------------------------------------

    /// Send a text message.
    ///
    /// `POST /ilink/bot/sendmessage`
    pub async fn send_message(
        &self,
        to_user_id: &str,
        text: &str,
        context_token: Option<&str>,
    ) -> Result<(), ChannelError> {
        self.send_request(&Self::request(
            to_user_id,
            text,
            context_token,
            Uuid::new_v4().to_string(),
        ))
        .await
        .map(|_| ())
    }

    pub(super) fn request(
        to_user_id: &str,
        text: &str,
        context_token: Option<&str>,
        client_id: String,
    ) -> SendMessageRequest {
        SendMessageRequest {
            msg: SendMessageMsg {
                to_user_id: to_user_id.to_string(),
                client_id,
                message_type: 2,
                message_state: 2,
                item_list: vec![SendMessageItem {
                    item_type: ITEM_TYPE_TEXT,
                    text_item: Some(SendTextItem { text: text.to_string() }),
                }],
                context_token: context_token.map(String::from),
            },
            base_info: serde_json::json!({}),
        }
    }

    pub(crate) async fn send_segment(
        &self,
        to: &str,
        remaining: &str,
        token: &str,
    ) -> Result<SentSegment, ChannelError> {
        let (body, consumed_bytes) = super::segment::next_request(to, remaining, token)
            .ok_or_else(|| ChannelError::InvalidConfig("no WeChat segment fits".into()))?;
        let response = self.send_request(&body).await?;
        let mut ids = vec![body.msg.client_id];
        for value in [&response, &response["data"], &response["msg"], &response["data"]["msg"]] {
            crate::quote::collect_ids(value, &mut ids);
        }
        Ok(SentSegment { consumed_bytes, ids })
    }

    async fn send_request(&self, body: &SendMessageRequest) -> Result<serde_json::Value, ChannelError> {
        let response = self
            .post("ilink/bot/sendmessage", body, WEIXIN_API_TIMEOUT)
            .send()
            .await
            .map_err(|err| {
                if err.is_connect() && !err.is_timeout() {
                    ChannelError::Unreachable
                } else {
                    ChannelError::Unconfirmed
                }
            })?;
        let status = response.status();
        let http = status.as_u16();
        if status.is_client_error() {
            return Err(ChannelError::Rejected {
                status: http,
                code: i64::from(http),
            });
        }
        if !status.is_success() && !status.is_server_error() {
            return Err(ChannelError::Unconfirmed);
        }
        let parsed = response.json::<serde_json::Value>().await.ok();
        if let Some(object) = parsed.as_ref().and_then(serde_json::Value::as_object) {
            let mut valid = true;
            for field in ["ret", "errcode"] {
                if let Some(value) = object.get(field) {
                    match value.as_i64() {
                        Some(0) => (),
                        Some(code) => return Err(ChannelError::Rejected { status: http, code }),
                        None => valid = false,
                    }
                }
            }
            if status.is_success() && valid {
                return Ok(parsed.expect("validated response object"));
            }
        }
        if status.is_server_error() {
            Err(ChannelError::HttpError { status: http })
        } else {
            Err(ChannelError::Unconfirmed)
        }
    }
}

pub(crate) struct SentSegment {
    pub consumed_bytes: usize,
    pub ids: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_rejection_is_not_success_and_does_not_leak_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/ilink/bot/sendmessage",
            axum::routing::post(|| async { r#"{"ret":-2,"errmsg":"secret-token"}"# }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = WeixinApi::new(Client::builder().no_proxy().build().unwrap(), &url, "secret-bot");
        let error = api
            .send_message("wx", "secret-text", Some("secret-token"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("-2"));
        assert!(!format!("{error} {error:?}").contains("secret"));
        server.abort();
    }

    #[tokio::test]
    async fn send_classifies_wire_responses() {
        use ChannelError::*;
        use axum::{Router, http::StatusCode, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let cases = [
            (200, "{}", "accepted"),
            (200, r#"{"ret":0,"errcode":0}"#, "accepted"),
            (200, r#"{"ret":0,"errcode":-3}"#, "rejected"),
            (200, r#"{"ret":null}"#, "unknown"),
            (200, r#"{"ret":"0"}"#, "unknown"),
            (200, r#"{"ret":0.5}"#, "unknown"),
            (200, "", "unknown"),
            (200, "secret", "unknown"),
            (200, "[]", "unknown"),
            (204, "", "unknown"),
            (302, "{}", "unknown"),
            (403, r#"{"ret":-3}"#, "forbidden"),
            (500, r#"{"errcode":-3}"#, "rejected"),
            (503, r#"{"ret":0}"#, "http"),
            (503, "secret", "http"),
        ];
        let mut app = Router::new();
        for (i, (status, body, _)) in cases.into_iter().enumerate() {
            app = app.route(
                &format!("/{i}/ilink/bot/sendmessage"),
                post(move || async move { (StatusCode::from_u16(status).unwrap(), body) }),
            );
        }
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        for (i, (status, _, expected)) in cases.into_iter().enumerate() {
            let api = WeixinApi::new(client.clone(), &format!("{base}/{i}"), "secret");
            let result = api.send_message("wx", "secret", Some("secret")).await;
            assert!(!format!("{result:?}").contains("secret"));
            let actual = match result {
                Ok(()) => "accepted",
                Err(Rejected { status: 403, code: 403 }) => "forbidden",
                Err(Rejected { status: s, code: -3 }) if s == status => "rejected",
                Err(HttpError { status: 503 }) => "http",
                Err(Unconfirmed) => "unknown",
                other => panic!("case {i}: {other:?}"),
            };
            assert_eq!(actual, expected, "case {i}");
        }
        server.abort();
        let _ = server.await;
        let api = WeixinApi::new(client, &base, "secret");
        assert!(matches!(api.send_message("wx", "hello", None).await, Err(Unreachable)));
    }

    #[test]
    fn debug_masks_inbound_and_outbound_secrets() {
        let raw = super::super::types::WeixinRawMessage {
            context_token: Some("secret".into()),
            ..Default::default()
        };
        let outgoing = SendMessageMsg {
            to_user_id: "wx".into(),
            client_id: "client".into(),
            message_type: 2,
            message_state: 2,
            item_list: vec![],
            context_token: Some("secret".into()),
        };
        let credentials: crate::types::PluginCredentials = serde_json::from_str(r#"{"bot_token":"secret"}"#).unwrap();
        for debug in [format!("{raw:?}"), format!("{outgoing:?}"), format!("{credentials:?}")] {
            assert!(debug.contains("<redacted>"));
            assert!(!debug.contains("secret"));
        }
    }

    #[tokio::test]
    async fn disconnect_and_timeout_are_unconfirmed() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for hang in [false, true] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0u8; 1024];
                assert!(socket.read(&mut buffer).await.unwrap() > 0);
                if hang {
                    std::future::pending::<()>().await;
                }
            }
        });
        let api = WeixinApi::new(Client::builder().no_proxy().build().unwrap(), &url, "secret");
        for _ in 0..2 {
            assert!(matches!(
                api.send_message("wx", "hello", None).await,
                Err(ChannelError::Unconfirmed)
            ));
        }
        server.abort();
    }

    #[test]
    fn api_stores_credentials() {
        let client = Client::new();
        let api = WeixinApi::new(client, "https://ilinkai.weixin.qq.com/", "tok_abc");
        assert_eq!(api.base_url, "https://ilinkai.weixin.qq.com");
        assert_eq!(api.bot_token(), "tok_abc");
    }

    #[test]
    fn api_normalizes_trailing_slash() {
        let client = Client::new();
        let api = WeixinApi::new(client, "https://ilinkai.weixin.qq.com///", "tok");
        assert!(api.base_url.ends_with("com"));
    }

    #[test]
    fn api_generates_wechat_uin() {
        let client = Client::new();
        let api = WeixinApi::new(client, "https://example.com", "tok");
        // base64 of 4 bytes should be 8 chars (with padding)
        assert_eq!(api.wechat_uin().len(), 8);
        // Should be valid base64
        let decoded = base64::engine::general_purpose::STANDARD.decode(api.wechat_uin());
        assert!(decoded.is_ok());
        assert_eq!(decoded.unwrap().len(), 4);
    }

    #[test]
    fn api_generates_different_uin_each_time() {
        let client1 = Client::new();
        let api1 = WeixinApi::new(client1, "https://example.com", "tok");
        let client2 = Client::new();
        let api2 = WeixinApi::new(client2, "https://example.com", "tok");
        // Extremely unlikely to collide (2^32 space)
        assert_ne!(api1.wechat_uin(), api2.wechat_uin());
    }
}
