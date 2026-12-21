mod data_source;
mod types;

use std::env;
use std::sync::{Arc, OnceLock};

use anyhow::Context;
use grammers_client::Client;
use grammers_client::message::{InputMessage, Message, ReplyMarkup};
use grammers_session::types::{PeerKind, PeerRef};
use jbot_core::core::medias::{Media, Sender};
use jbot_core::curl::get_client;
use jbot_core::progress::{Progress, ProgressStyle};
use regex::regex;
use tracing::{error, info, warn};
use wreq::header;

use self::data_source::{get_note, parse_msg};

const HELP: &'static str = "\
Misskey 解析。
用法: /misskey <url>";

static TOKEN: OnceLock<String> = OnceLock::new();

fn token() -> Option<&'static String> {
    TOKEN.get()
}

#[jbot_core::on_setup]
fn setup() -> anyhow::Result<()> {
    let token =
        env::var("misskey_token").context("environment variable \"misskey_token\" not found")?;
    let _ = TOKEN.set(token);

    Ok(())
}

#[jbot_core::on_new_message]
async fn new_message_handler(client: Client, message: Arc<Message>) {
    if token().is_none() {
        return;
    }
    if message.outgoing() {
        return;
    }

    let peer_id = message.peer_id();
    if peer_id.kind() != PeerKind::User {
        return;
    }

    let peer_ref = message
        .peer_ref()
        .await
        .ok()
        .and_then(|x| x)
        .unwrap_or_else(|| peer_id.to_ambient_ref());

    let re = regex!(r"misskey\.io/notes/([a-z0-9A-Z]{16})");

    let msg_id = message.id();
    let text = message.text();
    let mut note_id = None;

    if let Some(caps) = re.captures(&text) {
        let (_, [nid]) = caps.extract();
        note_id = Some(nid);
    }

    if note_id.is_none() && text.starts_with("/misskey") {
        if let Some(caps) = regex!("([a-z0-9A-Z]{16})").captures(&text) {
            let (_, [nid]) = caps.extract();
            note_id = Some(nid);
        }
    }

    if let Some(nid) = note_id {
        let sender = match MisskeySender::create(client.clone(), peer_ref, Some(msg_id), nid).await
        {
            Ok(sender) => sender,
            Err(e) => {
                error!("创建 MisskeySender 失败: {e}");
                return;
            }
        };
        sender.run().await;
    } else if text.starts_with("/misskey") {
        if let Err(e) = client
            .send_message(
                peer_ref,
                InputMessage::new().text(HELP).reply_to(Some(msg_id)),
            )
            .await
        {
            error!("发送帮助信息失败: {e:?}");
        }
    }
}

fn complete_buttons(#[allow(unused_variables)] message_ids: &[i32]) -> Option<ReplyMarkup> {
    let buttons = &[
        #[cfg(feature = "spoiler")]
        crate::plugins::spoiler::SwitchSpoilerButton::new(true, false, message_ids),
    ];
    if buttons.is_empty() {
        None
    } else {
        Some(ReplyMarkup::from_buttons_row(buttons))
    }
}

struct MisskeySender {
    sender: Sender,
    note_id: String,
}

impl MisskeySender {
    pub async fn create(
        client: Client,
        peer_ref: PeerRef,
        reply_to: Option<i32>,
        note_id: &str,
    ) -> anyhow::Result<Self> {
        info!("misskey note_id: {note_id}");

        let prefix = format!("[{note_id}]");
        let auchor = client
            .send_message(
                peer_ref,
                InputMessage::new()
                    .text(format!("{prefix} 请等待..."))
                    .reply_to(reply_to),
            )
            .await?;
        let bar = Progress::builder(auchor)
            .style(ProgressStyle::Plain)
            .prefix(&format!("{prefix} 媒体下载中"))
            .build();

        let referer = format!("https://misskey.com/notes/{note_id}");
        let mut headers = header::HeaderMap::new();
        headers.insert(header::REFERER, referer.parse().unwrap());
        headers.insert(header::ACCEPT, "*/*".parse().unwrap());
        let wreq_client = get_client().default_headers(headers).build()?;

        Ok(Self {
            sender: Sender {
                client,
                peer_ref,
                reply_to,
                bar,
                msg: String::new(),
                wreq_client,
                log_prefix: prefix,
            },
            note_id: note_id.to_string(),
        })
    }

    pub async fn run(mut self) {
        self.send_note().await;

        if let Ok(message) = self.sender.bar.finish().await {
            let _ = message.delete().await;
        }
    }

    async fn send_note(&mut self) {
        let note = match get_note(&self.sender.wreq_client, &self.note_id).await {
            Ok(note) => note,
            Err(e) => {
                match e {
                    types::Error::Api(err) => error!(
                        code = err.code,
                        message = err.message,
                        "获取 misskey 笔记失败: Api 错误"
                    ),
                    _ => error!("获取 misskey 笔记失败: {e}"),
                }
                let _ = self.sender.reply("获取 Misskey 笔记失败").await;
                return;
            }
        };

        self.sender.msg = parse_msg(&note);

        let medias: Option<Vec<_>> = note
            .files
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                let key = format!("misskey_{}_{}", self.note_id, index);
                let url = &file.url;
                let thumb_url = &file.thumbnail_url;
                let mime_type = &file.r#type;

                let media = Media::new(&key, url, Some(thumb_url), mime_type);
                if media.is_none() {
                    warn!(?file, "Media::new got none");
                }
                media
            })
            .collect();
        let Some(medias) = medias else {
            let _ = self
                .sender
                .reply(&format!("{} 暂不支持的媒体类型", self.sender.log_prefix))
                .await;
            return;
        };

        self.sender
            .send(medias, |message_ids| complete_buttons(message_ids))
            .await;
    }
}
