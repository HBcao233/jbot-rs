mod data_source;

use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use grammers_client::Client;
use grammers_client::media::InputVideo;
use grammers_client::message::{Button, InputMessage, Message, ReplyMarkup};
use grammers_client::update::Update;
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use jb_core::bili::is_pcdn;
use jb_core::bili::types::{self, BiliId};
use jbot_core::curl::{get_client, stream_download, stream_download_with_callback};
use jbot_core::database as db;
use jbot_core::progress::{Progress, ProgressStyle};
use jbot_core::utils::upload_file_with_progress;
use jbot_core::{FFmpeg, id};
use regex::regex;
use tokio::fs;
use tokio::sync::{Mutex, oneshot};
use tracing::{error, info, warn};
use url::Url;
use wreq::redirect::Policy;

use self::data_source::{get_bili, get_playurl, parse_msg};

const HELP: &str = "Bilibili 解析。用法: /bili <url>";

static SESSDATA: OnceLock<Option<String>> = OnceLock::new();

type Gaia = Arc<Mutex<HashMap<PeerId, oneshot::Sender<(String, String)>>>>;
static GAIA: OnceLock<Gaia> = OnceLock::new();

#[jbot_core::on_setup]
fn setup() -> anyhow::Result<()> {
    let sessdata = env::var("bili_SESSDATA").ok();
    if sessdata.is_none() {
        warn!("未提供 bili_SESSDATA, 可能会解析失败或画质受限");
    }
    let _ = SESSDATA.set(sessdata);
    Ok(())
}

fn gaia() -> Gaia {
    Arc::clone(GAIA.get_or_init(|| Arc::new(Mutex::new(HashMap::new()))))
}

#[jbot_core::on_new_message]
async fn handler(client: Client, message: Arc<Message>) {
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

    let re =
        regex!(r"(?:(?:https?://)?bilibili\.com/video/)?(av\d{2,16}|(?:BV|bv)[0-9a-zA-Z]{8,12})");
    let b23_re = regex!(r"(?:https?://)?(?:b23\.tv|bili2233\.cn)\\?/([0-9a-zA-Z]{7,7})");

    let msg_id = message.id();
    let mut text = message.text().to_string();
    // info!("text: {text}");
    if text.starts_with("validate=") {
        if let Some(tx) = gaia().lock().await.remove(&peer_id) {
            let arr: Vec<_> = text.split('&').collect();
            let [mut validate, mut seccode] = arr[..2] else {
                let _ = message.reply("结果格式不正确").await;
                return;
            };
            validate = validate.split('=').last().unwrap();
            seccode = seccode.split('=').last().unwrap();
            info!("validate: {}, seccode: {}", validate, seccode);
            let _ = tx.send((validate.to_string(), seccode.to_string()));
        } else {
            let _ = message.reply("验证已过期").await;
        }
        return;
    }

    let starts_with_bili = text.starts_with("/bili");

    if let Some(caps) = b23_re.captures(&text) {
        let (_, [b23_id]) = caps.extract();
        info!("b23.tv: {b23_id}");
        let url = format!("https://b23.tv/{}", b23_id);
        let wreq_client = get_client().build().unwrap();
        let response = match wreq_client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                error!("b23.tv请求失败: {e}");
                if let Err(e) = message.reply("短链解析失败").await {
                    error!("消息发送失败: {e}");
                }
                return;
            }
        };
        if let Some(location) = response
            .headers()
            .get("location")
            .and_then(|l| l.to_str().ok())
        {
            text = location.to_string();
        } else {
            if let Err(e) = message.reply("短链解析失败").await {
                error!("消息发送失败: {e}");
            }
            return;
        }
    }

    let mut matched = false;
    if let Some(caps) = re.captures(&text) {
        let (_, [id]) = caps.extract();
        info!("input: {id}");
        let bili_id = if id.starts_with('a') {
            let id = id.strip_prefix("av").unwrap();
            BiliId::AV(id.parse().unwrap())
        } else {
            BiliId::BV(id.to_string())
        };

        matched = true;
        let Some((aid, bvid)) = bili_id.to_raw() else {
            let _ = message.reply("avid/bvid 解析错误").await;
            return;
        };

        let sender = match BiliSender::create(
            client.clone(),
            peer_ref,
            Some(msg_id),
            aid,
            &bvid,
            None,
        )
        .await
        {
            Ok(sender) => sender,
            Err(e) => {
                error!("发送bili失败: {e:?}");
                return;
            }
        };
        sender.run().await;
    }

    if !matched && starts_with_bili {
        if let Err(e) = message.reply(HELP).await {
            error!("消息发送失败: {e}")
        }
    }
}

#[jbot_core::on_update]
async fn callback_handler(client: Client, update: Update, _session: Arc<SqliteSession>) {
    match update {
        Update::CallbackQuery(callback) => {
            let data = callback.data();
            let peer_id = callback.peer_id();
            let peer_ref = callback
                .peer_ref()
                .await
                .unwrap_or_default()
                .unwrap_or(peer_id.to_ambient_ref());
            let msg_id = match &callback.raw {
                tl::enums::Update::BotCallbackQuery(update) => Some(update.msg_id),
                _ => None,
            };

            if let Some((aid, p)) = GetBiliPageButton::from_data(data) {
                let bili_id = BiliId::AV(aid);
                let Some((aid, bvid)) = bili_id.to_raw() else {
                    error!(?aid, "aid 解析错误");
                    let _ = callback.answer().alert("aid 解析错误").send().await;
                    return;
                };
                let _ = callback.answer().send().await;

                let sender =
                    match BiliSender::create(client.clone(), peer_ref, msg_id, aid, &bvid, Some(p))
                        .await
                    {
                        Ok(sender) => sender,
                        Err(e) => {
                            error!("创建 BiliSender 失败: {e}");
                            return;
                        }
                    };
                sender.run().await;
            }
        }
        _ => {}
    }
}

struct BiliSender {
    client: Client,
    peer_ref: PeerRef,
    reply_to: Option<i32>,
    aid: u64,
    bvid: String,
    p: Option<u16>,
    prefix: String,
    msg: String,
    bar: Progress,
    wreq_client: wreq::Client,
    headers: Vec<(&'static str, String)>,
}

impl BiliSender {
    pub async fn create(
        client: Client,
        peer_ref: PeerRef,
        reply_to: Option<i32>,
        aid: u64,
        bvid: &str,
        p: Option<u16>,
    ) -> anyhow::Result<Self> {
        info!(aid, bvid, ?p, "BiliSender::create");

        let prefix = format!(
            "[{bvid}{}]",
            if let Some(some_p) = p {
                format!(" P{}", some_p)
            } else {
                String::new()
            }
        );
        let mid = client
            .send_message(
                peer_ref,
                InputMessage::new()
                    .text(format!("{prefix} 请等待..."))
                    .reply_to(reply_to),
            )
            .await?;
        let bar = Progress::builder(mid).build();
        let wreq_client = get_client().redirect(Policy::limited(1)).build()?;
        let referer = format!("https://www.bilibili.com/video/{}/", bvid);
        let headers = vec![("referer", referer)];

        Ok(Self {
            client,
            peer_ref,
            reply_to,
            aid,
            bvid: bvid.to_string(),
            p,
            prefix,
            msg: String::new(),
            bar,
            wreq_client,
            headers,
        })
    }

    async fn reply(&self, message: impl Into<InputMessage>) -> Option<Message> {
        match self
            .client
            .send_message(self.peer_ref, message.into().reply_to(self.reply_to))
            .await
        {
            Ok(message) => Some(message),
            Err(e) => {
                error!("{} 回复失败: {e}", self.prefix);
                None
            }
        }
    }

    pub async fn run(mut self) {
        let info = match get_bili(&self.wreq_client, self.aid, &self.bvid).await {
            Ok(info) => info,
            Err(e) => {
                error!("获取 bili 失败: {e}");
                if let Ok(mid) = self.bar.finish().await {
                    let _ = mid.edit(&format!("{} 获取信息失败", self.prefix)).await;
                }
                return;
            }
        };

        let Ok(len) = u16::try_from(info.pages.len()) else {
            return;
        };
        if len < 2 {
            self.p = Some(1);
        }
        let Some(p) = self.p else {
            let buttons: Vec<Button> = (1..=len)
                .map(|p| GetBiliPageButton::new(self.aid, p))
                .collect();
            let buttons = group_buttons(buttons);
            let reply_markup = ReplyMarkup::from_buttons(&buttons);

            if let Ok(mid) = self.bar.finish().await {
                let _ = mid
                    .edit(
                        InputMessage::new()
                            .text("检测到分P视频，请选择分集:")
                            .reply_markup(reply_markup),
                    )
                    .await;
            }
            return;
        };

        let Ok((msg, page, pic)) = parse_msg(info, p) else {
            if let Ok(mid) = self.bar.finish().await {
                let _ = mid.edit(format!("{} 视频分P 不存在", self.prefix)).await;
            }
            return;
        };
        self.msg = msg;

        self.send_video(&page, &pic).await;

        let key = format!("{}_{}", self.bvid, page.cid);
        self.send_pic(&pic, &key).await;

        if let Ok(mid) = self.bar.finish().await {
            let _ = mid.delete().await;
        }
    }

    async fn send_video(&self, page: &types::Page, pic: &str) {
        let cid = page.cid;
        let key = format!("{}_{}", self.bvid, cid);

        let input_media: Option<tl::enums::InputMedia> =
            if let Some(media) = db::get_media(&key).await.unwrap() {
                info!("使用已发送过的媒体: {key}");
                Some(media)
            } else {
                self.resolve_video(page, &key, pic).await
            };

        let mut input_message = InputMessage::new().html(&self.msg).reply_to(self.reply_to);
        if let Some(m) = input_media {
            input_message = input_message.media(m);
        }

        let message = match self.client.send_message(self.peer_ref, input_message).await {
            Ok(message) => message,
            Err(e) => {
                error!("消息发送失败: {e}");
                return;
            }
        };

        match db::insert_from_message(&message, Some(&key)).await {
            Ok(_) => {
                info!("添加缓存视频: {key}");
            }
            Err(e) => {
                error!("添加缓存视频 {key} 失败: {e}");
            }
        }
    }

    async fn resolve_video(
        &self,
        page: &types::Page,
        key: &str,
        pic: &str,
    ) -> Option<tl::enums::InputMedia> {
        let cid = page.cid;
        let duration = Duration::from_secs(page.duration as u64);
        let w: i32 = page.dimension.width.into();
        let h: i32 = page.dimension.height.into();
        let first_frame = page.first_frame.as_deref().unwrap_or(pic);

        let playurl = match get_playurl(&self.wreq_client, self.aid, &self.bvid, cid, None).await {
            Ok(p) => p,
            Err(e) => {
                error!("{} 获取视频流失败: {e}", self.prefix);
                self.reply(&format!("{} 获取视频流信息失败", self.prefix))
                    .await;
                return None;
            }
        };

        let thumb_name = format!("{key}_thumb.jpg");
        let thumb = match stream_download(
            &self.wreq_client,
            &first_frame,
            &thumb_name,
            &self.headers,
        )
        .await
        {
            Ok(path) => match self.client.upload_file(path).await {
                Ok(uploaded) => Some(uploaded),
                Err(e) => {
                    warn!("上传 {thumb_name} 失败: {e}");
                    None
                }
            },
            Err(e) => {
                warn!("下载 {thumb_name} 失败: {e}");
                None
            }
        };

        let mut videos = Vec::new();
        let mut audios = Vec::new();
        let re = regex!(r"https://[^/]*akamaized\.net");
        const HW_CDN: &str = "https://upos-sz-mirrorcos.bilivideo.com";

        if let Some(ref dash) = playurl.dash {
            for v in dash.video.iter() {
                if v.mime_type == "video/mp4" && v.codecid == 7 {
                    let mut urls = Vec::with_capacity(1 + v.backup_url.len());
                    urls.push(re.replace(&v.base_url, HW_CDN));
                    urls.extend(v.backup_url.iter().map(|u| re.replace(u, HW_CDN)));
                    videos.push(Video { id: v.id, urls });
                }
            }

            if let Some(ref audio) = dash.audio {
                for v in audio.iter() {
                    if v.mime_type == "audio/mp4" {
                        let mut urls = Vec::with_capacity(1 + v.backup_url.len());
                        urls.push(re.replace(&v.base_url, HW_CDN));
                        urls.extend(v.backup_url.iter().map(|u| re.replace(u, HW_CDN)));
                        audios.push(Audio { id: v.id, urls });
                    }
                }
            }
        }

        if let Some(ref durl) = playurl.durl {
            let types::DurlInfo {
                url, backup_url, ..
            } = durl.iter().next().unwrap();
            let mut urls =
                Vec::with_capacity(1 + backup_url.as_ref().map(|b| b.len()).unwrap_or(0));

            urls.push(re.replace(url, HW_CDN));

            if let Some(backup) = backup_url {
                urls.extend(backup.iter().map(|u| re.replace(u, HW_CDN)));
            }

            videos.push(Video {
                id: playurl.quality.unwrap(),
                urls,
            });
        }

        let video = videos.into_iter().max_by_key(|x| x.id)?;

        info!("{} 使用 video id: {}", self.prefix, video.id);
        let video_name = format!("{key}_video.mp4");
        let Some(video_path) = self.resolve_stream(&video.urls, "视频", &video_name).await else {
            return None;
        };

        let name = format!("{key}.mp4");

        let path = match audios.into_iter().max_by_key(|x| x.id) {
            None => video_path,
            Some(audio) => {
                info!("使用 audio id: {}", audio.id);
                let audio_name = format!("{key}_audio.mp4");
                let Some(audio_path) = self.resolve_stream(&audio.urls, "音频", &audio_name).await
                else {
                    return None;
                };

                let tip = format!("{} 处理中...", self.prefix);
                info!("{tip}");
                self.bar.set_style(ProgressStyle::Time);
                self.bar.set_prefix(&tip);

                match merge_media(audio_path, video_path, &name, |current, total| {
                    self.bar.update(current, total);
                })
                .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        let tip = format!("{} 音视频流合并失败", self.prefix);
                        error!("{tip}: {e}");
                        let _ = self.reply(&tip).await;
                        return None;
                    }
                }
            }
        };

        let tip = format!("{} 上传中...", self.prefix);
        info!("{tip}");
        self.bar.set_style(ProgressStyle::Size);
        self.bar.set_prefix(&tip);
        let Ok(uploaded) = upload_file_with_progress(&self.client, path, |uploaded, total| {
            self.bar.update(uploaded, Some(total));
        })
        .await
        else {
            let tip = format!("{} 上传失败", self.prefix);
            let _ = self.reply(&tip).await;
            return None;
        };

        Some(
            InputVideo::new(uploaded)
                .spoiler(false)
                .thumb(thumb)
                .mime_type("video/mp4")
                .duration(duration)
                .size(w, h)
                .supports_streaming(true)
                .into(),
        )
    }

    async fn resolve_stream<'a>(
        &self,
        urls: &[Cow<'a, str>],
        ty: &'static str,
        file_name: &str,
    ) -> Option<PathBuf> {
        let mut iter = urls.iter();
        let mut i = 0;
        loop {
            let url = match iter.next() {
                Some(url) => {
                    let u = Url::parse(url).unwrap();
                    let host = u.host_str().unwrap();
                    if is_pcdn(host) {
                        continue;
                    }

                    info!("CDN: {}", host);
                    url
                }
                None => {
                    error!("{} 所有{ty}下载尝试失败", self.prefix);
                    let tip = format!("{} 所有{ty}下载尝试失败，请重试", self.prefix);
                    let _ = self.reply(&tip).await;
                    return None;
                }
            };

            let tip = format!(
                "{} 下载{ty}中{}...",
                self.prefix,
                if i == 0 {
                    String::new()
                } else {
                    format!(" (重试 {i})")
                }
            );
            info!("{tip}");
            self.bar.set_style(ProgressStyle::Size);
            self.bar.set_prefix(&tip);

            match stream_download_with_callback(
                &self.wreq_client,
                url,
                &file_name,
                &self.headers,
                |downloaded, total| {
                    self.bar.update(downloaded, total);
                },
            )
            .await
            {
                Ok(path) => break Some(path),
                Err(e) => {
                    warn!("{} i={i} {ty}下载失败: {e}", self.prefix);
                }
            }

            i += 1;
        }
    }

    async fn send_pic(&self, pic: &str, key: &str) {
        let name = format!("{key}_pic.jpg");
        let path = match stream_download(&self.wreq_client, &pic, &name, &self.headers).await {
            Ok(path) => path,
            Err(e) => {
                error!("{} 封面下载失败: {e}", self.prefix);
                return;
            }
        };

        let Ok(uploaded) = self.client.upload_file(path).await else {
            error!("{} 上传封面失败", self.prefix);
            return;
        };

        let _ = self.reply(InputMessage::new().photo(uploaded)).await;
    }
}

struct Video<'a> {
    id: i32,
    urls: Vec<Cow<'a, str>>,
}

struct Audio<'a> {
    id: i32,
    urls: Vec<Cow<'a, str>>,
}

pub async fn merge_media<F>(
    audio_path: PathBuf,
    video_path: PathBuf,
    name: &str,
    progress_callback: F,
) -> anyhow::Result<PathBuf>
where
    F: Fn(usize, Option<usize>),
{
    let cache_dir = Path::new("cache");
    if let Err(e) = fs::create_dir_all(cache_dir).await {
        error!("缓存文件夹创建失败: {e:?}");
    }

    let path = cache_dir.join(name);
    if path.is_file() {
        return Ok(path);
    }

    let (status, stderr) = FFmpeg::new()
        .arg("-i")
        .arg(audio_path)
        .arg("-i")
        .arg(video_path)
        .args(["-c:a", "copy", "-c:v", "copy", "-y"])
        .arg(&path)
        .run_with_progress(progress_callback)
        .await?;

    if !status.success() {
        error!("合并媒体失败 ({:?}): {stderr}", status.code());
        return Err(anyhow::anyhow!("convert failed"));
    }

    Ok(path)
}

pub struct GetBiliPageButton;

impl GetBiliPageButton {
    const ID: [u8; 4] = id!("get_bili_page");

    pub fn new(aid: u64, p: u16) -> Button {
        let mut data = Vec::with_capacity(14);
        data.extend_from_slice(&Self::ID);
        data.extend_from_slice(&aid.to_le_bytes());
        data.extend_from_slice(&p.to_le_bytes());
        Button::data(format!("P{p}"), data)
    }

    pub fn from_data(data: &[u8]) -> Option<(u64, u16)> {
        if &data[..4] == &Self::ID {
            let aid = u64::from_le_bytes(data[4..12].try_into().unwrap());
            let p = u16::from_le_bytes(data[12..14].try_into().unwrap());
            Some((aid, p))
        } else {
            None
        }
    }
}

fn group_buttons(buttons: Vec<Button>) -> Vec<Vec<Button>> {
    let row_count = buttons.len().div_ceil(8);
    let base = buttons.len() / row_count;
    let extra = buttons.len() % row_count;

    let mut iter = buttons.into_iter();
    (0..row_count)
        .map(|i| {
            let count = base + usize::from(i < extra);
            iter.by_ref().take(count).collect()
        })
        .collect()
}
