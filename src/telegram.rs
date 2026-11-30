use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Message {
        chat_id: i64,
        user_id: i64,
        text: String,
    },
    Callback {
        id: String,
        chat_id: i64,
        user_id: i64,
        message_id: i64,
        data: String,
    },
}

/// Inline keyboard: rows of (label, callback_data). Data starting with
/// `http://` or `https://` makes a link button instead.
pub type Keyboard = Vec<Vec<(String, String)>>;

pub struct Telegram {
    api_url: String,
    token: String,
    agent: ureq::Agent,
}

impl Telegram {
    pub fn new(api_url: &str, token: &str) -> Telegram {
        Telegram {
            api_url: api_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(60))
                .build(),
        }
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.api_url, self.token)
    }

    /// Calls a Bot API method. Errors never include the URL, which holds the token.
    fn call(&self, method: &str, body: Value) -> Result<Value> {
        let res = self.agent.post(&self.method_url(method)).send_json(body);
        finish(method, res)
    }

    /// Calls a method that uploads files: `fields` as form fields, plus
    /// `files` = (field, file name, content type, bytes).
    fn upload(
        &self,
        method: &str,
        fields: &[(&str, String)],
        files: &[(&str, &str, &str, &[u8])],
    ) -> Result<Value> {
        let (boundary, body) = multipart(fields, files);
        let res = self
            .agent
            .post(&self.method_url(method))
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body);
        finish(method, res)
    }
}

/// Turns a Bot API response into its `result`, or an error without the URL.
fn finish(method: &str, res: Result<ureq::Response, ureq::Error>) -> Result<Value> {
    let resp: Value = match res {
        Ok(r) => r.into_json()?,
        Err(ureq::Error::Status(code, r)) => {
            let desc = r
                .into_json::<Value>()
                .ok()
                .and_then(|v| {
                    v.get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            return Err(anyhow!("telegram {method}: HTTP {code} {desc}"));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(anyhow!("telegram {method}: transport error {:?}", t.kind()));
        }
    };
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(anyhow!("telegram {method} failed: {resp}"))
    }
}

impl Telegram {
    pub fn get_updates(&self, offset: i64, timeout_secs: u32) -> Result<(i64, Vec<Update>)> {
        let result = self.call(
            "getUpdates",
            json!({
                "offset": offset,
                "timeout": timeout_secs,
                "allowed_updates": ["message", "callback_query"],
            }),
        )?;
        Ok(parse_updates(&result, offset))
    }

    pub fn send(&self, chat_id: i64, html: &str, kb: Option<&Keyboard>) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "link_preview_options": {"is_disabled": true},
        });
        if let Some(kb) = kb {
            body["reply_markup"] = keyboard_json(kb);
        }
        self.call("sendMessage", body).map(|_| ())
    }

    pub fn send_photo(
        &self,
        chat_id: i64,
        photo_url: &str,
        caption_html: &str,
        kb: Option<&Keyboard>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "photo": photo_url,
            "caption": caption_html,
            "parse_mode": "HTML",
        });
        if let Some(kb) = kb {
            body["reply_markup"] = keyboard_json(kb);
        }
        self.call("sendPhoto", body).map(|_| ())
    }

    /// Uploads a PNG as a photo.
    pub fn send_photo_png(
        &self,
        chat_id: i64,
        png: &[u8],
        caption_html: &str,
        kb: Option<&Keyboard>,
    ) -> Result<()> {
        let mut fields = vec![
            ("chat_id", chat_id.to_string()),
            ("caption", caption_html.to_string()),
            ("parse_mode", "HTML".to_string()),
        ];
        if let Some(kb) = kb {
            fields.push(("reply_markup", keyboard_json(kb).to_string()));
        }
        self.upload(
            "sendPhoto",
            &fields,
            &[("photo", "prices.png", "image/png", png)],
        )
        .map(|_| ())
    }

    /// Uploads a file as a document (sent uncompressed).
    pub fn send_document(
        &self,
        chat_id: i64,
        file_name: &str,
        bytes: &[u8],
        caption_html: &str,
    ) -> Result<()> {
        let fields = [
            ("chat_id", chat_id.to_string()),
            ("caption", caption_html.to_string()),
            ("parse_mode", "HTML".to_string()),
        ];
        let mime = if file_name.ends_with(".png") {
            "image/png"
        } else if file_name.ends_with(".csv") {
            "text/csv"
        } else {
            "application/octet-stream"
        };
        self.upload(
            "sendDocument",
            &fields,
            &[("document", file_name, mime, bytes)],
        )
        .map(|_| ())
    }

    /// Replaces a photo message's picture, caption and keyboard.
    pub fn edit_media_png(
        &self,
        chat_id: i64,
        message_id: i64,
        png: &[u8],
        caption_html: &str,
        kb: Option<&Keyboard>,
    ) -> Result<()> {
        let media = json!({
            "type": "photo",
            "media": "attach://photo",
            "caption": caption_html,
            "parse_mode": "HTML",
        });
        let mut fields = vec![
            ("chat_id", chat_id.to_string()),
            ("message_id", message_id.to_string()),
            ("media", media.to_string()),
        ];
        if let Some(kb) = kb {
            fields.push(("reply_markup", keyboard_json(kb).to_string()));
        }
        self.upload(
            "editMessageMedia",
            &fields,
            &[("photo", "prices.png", "image/png", png)],
        )
        .map(|_| ())
    }

    /// Sends PNGs as one album with `caption_html` under it (albums carry
    /// no buttons, so they forward cleanly).
    pub fn send_album_png(&self, chat_id: i64, pngs: &[&[u8]], caption_html: &str) -> Result<()> {
        let names: Vec<String> = (0..pngs.len()).map(|i| format!("p{i}")).collect();
        let media: Vec<Value> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut m = json!({"type": "photo", "media": format!("attach://{name}")});
                if i == 0 {
                    m["caption"] = json!(caption_html);
                    m["parse_mode"] = json!("HTML");
                }
                m
            })
            .collect();
        let fields = [
            ("chat_id", chat_id.to_string()),
            ("media", Value::Array(media).to_string()),
        ];
        let file_names: Vec<String> = names.iter().map(|n| format!("{n}.png")).collect();
        let files: Vec<(&str, &str, &str, &[u8])> = names
            .iter()
            .zip(&file_names)
            .zip(pngs)
            .map(|((name, file), png)| (name.as_str(), file.as_str(), "image/png", *png))
            .collect();
        self.upload("sendMediaGroup", &fields, &files).map(|_| ())
    }

    /// Replaces the caption (and keyboard) of a photo message.
    pub fn edit_caption(
        &self,
        chat_id: i64,
        message_id: i64,
        caption_html: &str,
        kb: Option<&Keyboard>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "caption": caption_html,
            "parse_mode": "HTML",
        });
        if let Some(kb) = kb {
            body["reply_markup"] = keyboard_json(kb);
        }
        self.call("editMessageCaption", body).map(|_| ())
    }

    pub fn edit(
        &self,
        chat_id: i64,
        message_id: i64,
        html: &str,
        kb: Option<&Keyboard>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": html,
            "parse_mode": "HTML",
            "link_preview_options": {"is_disabled": true},
        });
        if let Some(kb) = kb {
            body["reply_markup"] = keyboard_json(kb);
        }
        self.call("editMessageText", body).map(|_| ())
    }

    pub fn answer_callback(&self, id: &str, text: &str) -> Result<()> {
        self.call(
            "answerCallbackQuery",
            json!({"callback_query_id": id, "text": text}),
        )
        .map(|_| ())
    }

    /// The bot's @username; also proves the token works.
    pub fn get_me(&self) -> Result<String> {
        let me = self.call("getMe", json!({}))?;
        Ok(me
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    pub fn set_commands(&self) -> Result<()> {
        self.call(
            "setMyCommands",
            json!({"commands": [
                {"command": "list", "description": "Your searches"},
                {"command": "check", "description": "Check all searches now"},
                {"command": "selftest", "description": "Test Airbnb access and calendar checks"},
                {"command": "prices", "description": "Price every free stay of one listing"},
                {"command": "help", "description": "How to use the bot"},
            ]}),
        )
        .map(|_| ())
    }
}

/// A multipart/form-data body; returns (boundary, body).
fn multipart(fields: &[(&str, String)], files: &[(&str, &str, &str, &[u8])]) -> (String, Vec<u8>) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let boundary = format!("----airbnb-notifier-{nanos:x}");
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    for (field, file_name, mime, bytes) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{file_name}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

fn keyboard_json(kb: &Keyboard) -> Value {
    let rows: Vec<Value> = kb
        .iter()
        .map(|row| {
            Value::Array(
                row.iter()
                    .map(|(text, data)| {
                        if data.starts_with("https://") || data.starts_with("http://") {
                            json!({"text": text, "url": data})
                        } else {
                            json!({"text": text, "callback_data": data})
                        }
                    })
                    .collect(),
            )
        })
        .collect();
    json!({ "inline_keyboard": rows })
}

/// Parses a getUpdates result. Returns the next offset and the updates we care about.
pub fn parse_updates(result: &Value, offset: i64) -> (i64, Vec<Update>) {
    let mut next = offset;
    let mut out = Vec::new();
    for item in result.as_array().into_iter().flatten() {
        if let Some(uid) = item.get("update_id").and_then(Value::as_i64) {
            next = next.max(uid + 1);
        }
        if let Some(m) = item.get("message") {
            let chat_id = m.pointer("/chat/id").and_then(Value::as_i64);
            let user_id = m.pointer("/from/id").and_then(Value::as_i64);
            let text = m.get("text").and_then(Value::as_str);
            if let (Some(chat_id), Some(user_id), Some(text)) = (chat_id, user_id, text) {
                out.push(Update::Message {
                    chat_id,
                    user_id,
                    text: text.to_string(),
                });
            }
        } else if let Some(c) = item.get("callback_query") {
            let id = c.get("id").and_then(Value::as_str);
            let user_id = c.pointer("/from/id").and_then(Value::as_i64);
            let chat_id = c.pointer("/message/chat/id").and_then(Value::as_i64);
            let message_id = c.pointer("/message/message_id").and_then(Value::as_i64);
            let data = c.get("data").and_then(Value::as_str);
            if let (Some(id), Some(user_id), Some(chat_id), Some(message_id), Some(data)) =
                (id, user_id, chat_id, message_id, data)
            {
                out.push(Update::Callback {
                    id: id.to_string(),
                    chat_id,
                    user_id,
                    message_id,
                    data: data.to_string(),
                });
            }
        }
    }
    (next, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_messages_and_callbacks() {
        let v: Value = serde_json::from_str(
            r#"[
              {"update_id": 10, "message": {"text": "/start", "chat": {"id": 5}, "from": {"id": 7}}},
              {"update_id": 11, "message": {"chat": {"id": 5}, "from": {"id": 7}, "photo": []}},
              {"update_id": 12, "edited_message": {"text": "x", "chat": {"id": 5}, "from": {"id": 7}}},
              {"update_id": 12, "callback_query": {"id": "incomplete"}},
              {"update_id": 12, "callback_query": {"id": "q", "from": {"id": 7}, "data": "p:3",
                "message": {"message_id": 99, "chat": {"id": 5}}}}
            ]"#,
        )
        .unwrap();
        let (next, ups) = parse_updates(&v, 0);
        assert_eq!(next, 13);
        assert_eq!(ups.len(), 2);
        assert_eq!(
            ups[0],
            Update::Message {
                chat_id: 5,
                user_id: 7,
                text: "/start".into()
            }
        );
        assert_eq!(
            ups[1],
            Update::Callback {
                id: "q".into(),
                chat_id: 5,
                user_id: 7,
                message_id: 99,
                data: "p:3".into()
            }
        );
    }

    #[test]
    fn empty_keeps_offset() {
        let (next, ups) = parse_updates(&Value::Array(vec![]), 42);
        assert_eq!(next, 42);
        assert!(ups.is_empty());
    }
}
