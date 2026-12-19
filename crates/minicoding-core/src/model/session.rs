//! 会话模型：`Session` / `SessionId` / `StopReason` / `TurnOutcome` / `UserInput`。

use crate::model::{Message, Task};
use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// 会话 ID（ULID 字符串）。
pub type SessionId = String;

/// 会话元数据（轻量列出，不加载消息）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub struct SessionMeta {
    pub id: SessionId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub message_count: usize,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    #[serde(with = "time::serde::rfc3339")]
    pub last_message_at: OffsetDateTime,
    /// 会话摘要（首条用户消息或 LLM 生成摘要，供侧边栏展示；可能为空）。
    #[serde(default)]
    pub summary: Option<String>,
    /// 任务列表（跨压缩保留，见 `design.md` §18.5、C-31）。
    ///
    /// 任务列表存 `SessionMeta` 而非 `messages`，不受上下文压缩管道影响；
    /// Runtime 负责在 `TaskStore` 与该字段间同步状态。
    #[serde(default)]
    pub tasks: Vec<Task>,
}

/// 会话（运行时镜像，与 storage 一致）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub struct Session {
    pub id: SessionId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub workdir: Utf8PathBuf,
    /// 配置 hash，用于 resume 时校验一致性。
    /// 配置 hash（resume 一致性校验）。wire 为 JSON number（bigint 谎言修正）。
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub config_hash: u64,
    pub messages: Vec<Message>,
}

impl Session {
    /// 创建新会话（空消息）。
    #[must_use]
    pub fn new(workdir: Utf8PathBuf, config_hash: u64) -> Self {
        Self {
            id: ulid::Ulid::new().to_string(),
            created_at: OffsetDateTime::now_utc(),
            workdir,
            config_hash,
            messages: Vec::new(),
        }
    }
}

/// LLM 停止原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    ToolUse,
    Stopped,
    Interrupted,
    /// 内容过滤命中——`OpenAI` `content_filter` / `delta.refusal`。
    /// 此前归入 `Stopped`，用户看到"模型莫名闭嘴"；结构化后前端可提示"被安全
    /// 策略拦截"。
    Filtered {
        reason: String,
    },
}

/// 一轮对话的结果。
#[derive(Debug)]
pub enum TurnOutcome {
    /// 正常完成（含最终消息）。
    Finished(Message),
    /// 被中断（含已生成的部分消息）。
    Interrupted(Message),
    /// 失败。
    Failed(crate::model::RuntimeError),
}

/// 用户输入提示类型（影响上下文构建）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
#[serde(rename_all = "snake_case")]
pub enum ContextHint {
    /// 普通提问。
    #[default]
    Question,
    /// 代码编辑任务。
    Edit,
    /// 探索/搜索任务。
    Explore,
}

/// 附件（文件或图片）。
///
/// `Image.data` 在 JSON 线协议上默认序列化为紧凑 Base64 字符串（较整型数组节省 ~65% 体积），
/// 反序列化同时兼容 Base64 字符串与历史 `Vec<u8>` 字节数组，保持完全向后兼容。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Attachment {
    File(#[cfg_attr(feature = "ts", ts(type = "string"))] Utf8PathBuf),
    Image {
        #[serde(
            serialize_with = "serialize_base64_bytes",
            deserialize_with = "deserialize_bytes_or_base64"
        )]
        #[cfg_attr(feature = "ts", ts(type = "string | Array<number>"))]
        data: Vec<u8>,
        mime: String,
    },
}

fn serialize_base64_bytes<S: serde::Serializer>(
    bytes: &[u8],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let encoded = crate::runtime::harness::encode_base64(bytes);
    serializer.serialize_str(&encoded)
}

fn deserialize_bytes_or_base64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<u8>, D::Error> {
    struct BytesOrBase64Visitor;

    impl<'de> serde::de::Visitor<'de> for BytesOrBase64Visitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a Base64 string or a byte array")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            crate::runtime::harness::decode_base64(value).map_err(E::custom)
        }

        fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
            Ok(value.to_vec())
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(64 * 1024));
            while let Some(byte) = seq.next_element::<u8>()? {
                out.push(byte);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(BytesOrBase64Visitor)
}

/// 用户输入。
#[derive(Debug, Clone)]
pub struct UserInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub context_hint: ContextHint,
}

impl UserInput {
    /// 从纯文本创建。
    #[must_use]
    pub fn from_text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
            context_hint: ContextHint::Question,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn attachment_image_accepts_base64_string_and_legacy_byte_array() {
        let from_b64: Attachment =
            serde_json::from_str(r#"{"type":"image","mime":"image/png","data":"iVBORw=="}"#)
                .expect("base64 string");
        assert!(matches!(
            &from_b64,
            Attachment::Image { data, mime } if mime == "image/png" && data == &[0x89, 0x50, 0x4e, 0x47]
        ));

        let from_arr: Attachment =
            serde_json::from_str(r#"{"type":"image","mime":"image/png","data":[137,80,78,71]}"#)
                .expect("legacy byte array");
        assert!(matches!(
            &from_arr,
            Attachment::Image { data, mime } if mime == "image/png" && data == &[0x89, 0x50, 0x4e, 0x47]
        ));

        let serialized = serde_json::to_string(&from_b64).expect("serialize");
        assert!(serialized.contains(r#""data":"iVBORw==""#), "{serialized}");

        assert!(
            serde_json::from_str::<Attachment>(
                r#"{"type":"image","mime":"image/png","data":"***invalid***"}"#
            )
            .is_err()
        );
    }
}
