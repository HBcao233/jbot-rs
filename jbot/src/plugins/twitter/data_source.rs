use std::borrow::Cow;
use std::path::Path;

use jiff::Timestamp;
use regex::regex;
use serde_json::{Value, json};
use tokio::fs;
use tracing::{error, info, warn};
use wreq::StatusCode;
use wreq::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderName, HeaderValue};

use super::tweet::{GetTweetError, Tweet, TweetRaw};

const GET_TWEET_DETAIL_URL: &'static str =
    "https://x.com/i/api/graphql/u5Tij6ERlSH2LZvCUqallw/TweetDetail";

const FEATURES: &str = r#"{"rweb_video_screen_enabled":false,"payments_enabled":false,"rweb_xchat_enabled":false,"profile_label_improvements_pcf_label_in_post_enabled":true,"rweb_tipjar_consumption_enabled":true,"verified_phone_label_enabled":false,"creator_subscriptions_tweet_preview_api_enabled":true,"responsive_web_graphql_timeline_navigation_enabled":true,"responsive_web_graphql_skip_user_profile_image_extensions_enabled":false,"premium_content_api_read_enabled":false,"communities_web_enable_tweet_community_results_fetch":true,"c9s_tweet_anatomy_moderator_badge_enabled":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_analyze_post_followups_enabled":true,"responsive_web_jetfuel_frame":true,"responsive_web_grok_share_attachment_enabled":true,"articles_preview_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":true,"tweet_awards_web_tipping_enabled":false,"responsive_web_grok_show_grok_translated_post":false,"responsive_web_grok_analysis_button_from_backend":false,"creator_subscriptions_quote_tweet_preview_enabled":false,"freedom_of_speech_not_reach_fetch_enabled":true,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_inline_media_enabled":true,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"responsive_web_grok_community_note_auto_translation_is_enabled":false,"responsive_web_enhance_cards_enabled":false}"#;
const FIELD_TOGGLES: &str = r#"{"withArticleRichContentState":true,"withArticlePlainText":false,"withGrokAnalyze":false,"withDisallowedReplyControls":false}"#;

fn csrf_token() -> String {
    super::CSRF_TOKEN.get().unwrap().to_string()
}

fn auth_token() -> String {
    super::AUTH_TOKEN.get().unwrap().to_string()
}

fn twitter_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA"));
    headers.insert(
        COOKIE,
        HeaderValue::from_str(&format!(
            "auth_token={}; ct0={}",
            auth_token(),
            csrf_token()
        ))
        .unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-csrf-token"),
        HeaderValue::from_str(&csrf_token()).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-twitter-client-language"),
        HeaderValue::from_static("zh-cn"),
    );
    headers.insert(
        HeaderName::from_static("x-twitter-active-user"),
        HeaderValue::from_static("yes"),
    );
    headers
}

pub async fn get_tweet(client: &wreq::Client, tid: u64) -> Result<Tweet, GetTweetError> {
    let cache_dir = Path::new("cache/tweets");
    if let Err(e) = fs::create_dir_all(cache_dir).await {
        error!("缓存文件夹创建失败: {e:?}");
    }

    let cache_file = cache_dir.join(&format!("{tid}.json"));
    let mut res: Value = if let Ok(text) = fs::read_to_string(&cache_file).await {
        info!("使用缓存: {}", cache_file.display());
        serde_json::from_str(&text)?
    } else {
        let variables = json!({
            "focalTweetId": tid,
            "with_rux_injections": false,
            "rankingMode": "Relevance",
            "includePromotedContent": true,
            "withCommunity": true,
            "withQuickPromoteEligibilityTweetFields": true,
            "withBirdwatchNotes": true,
            "withVoice": true,
        });

        let response = client
            .get(GET_TWEET_DETAIL_URL)
            .headers(twitter_headers())
            .query(&[
                ("variables", variables.to_string()),
                ("features", FEATURES.to_string()),
                ("fieldToggles", FIELD_TOGGLES.to_string()),
            ])
            .send()
            .await?;
        let status = response.status();
        if status != StatusCode::OK {
            return Err(GetTweetError::Status(status.as_u16()));
        }

        let res = response.json().await?;
        let pretty = serde_json::to_string_pretty(&res)?;
        if let Err(e) = fs::write(&cache_file, &pretty).await {
            error!("缓存json文件失败: {e:?}");
        } else {
            info!("写入缓存: {}", cache_file.display());
        }
        res
    };

    // api errors.
    if let Some(errors) = res["errors"].as_array() {
        if let Some(first) = errors.first() {
            if first["code"].as_i64() == Some(144) {
                return Err(GetTweetError::NotFound);
            }
            let msg = first["message"].as_str().unwrap_or("unknown").to_string();
            return Err(GetTweetError::Api(msg));
        }
    }

    // get entries.
    let instructions =
        res["data"]["threaded_conversation_with_injections_v2"]["instructions"].take();
    let instructions_arr = match instructions {
        Value::Array(v) => v,
        _ => {
            return Err(GetTweetError::ParseFailed(
                "instructions not found".to_string(),
            ));
        }
    };
    let entries = instructions_arr
        .into_iter()
        .find_map(|mut inst| match inst["entries"].take() {
            Value::Array(v) => Some(v),
            _ => None,
        })
        .ok_or(GetTweetError::ParseFailed("entries not found".to_string()))?
        .into_iter()
        .map(|mut v| v.take());

    // find tweet entry.
    let target_id_upper = format!("Tweet-{tid}");
    let target_id_lower = format!("tweet-{tid}");

    let mut tweet_entry = entries
        .into_iter()
        .find(|e| {
            let eid = e["entryId"].as_str().unwrap_or("");
            eid == target_id_upper || eid == target_id_lower
        })
        .ok_or(GetTweetError::ParseFailed("entry not found".to_string()))?;

    // finish parse.
    let mut tweet_results = tweet_entry["content"]["itemContent"]["tweet_results"].take();
    if tweet_results.is_null() {
        return Err(GetTweetError::ParseFailed(
            "tweet_results not found".to_string(),
        ));
    }
    let mut tweet_result = tweet_results["result"].take();
    if tweet_result.is_null() {
        return Err(GetTweetError::NotFound);
    }

    let tweet = if tweet_result["tweet"].is_null() {
        tweet_result
    } else {
        tweet_result["tweet"].take()
    };

    let raw: TweetRaw = serde_json::from_value(tweet)?;
    if let Some(tombstone) = raw.tombstone {
        return Err(GetTweetError::Api(tombstone.text.text));
    }

    if raw.legacy.is_none() || raw.core.is_none() {
        return Err(GetTweetError::Api("legacy 不存在".to_string()));
    }

    Ok(raw.into())
}

pub fn parse_msg(tweet: &Tweet, brief: bool) -> String {
    let author = &tweet.author;
    let name = &replace_unsupported_characters(&author.name);
    let username = &author.screen_name;
    let tid = &tweet.id;

    let msg = format!(
        "<a href=\"https://x.com/{username}/status/{tid}\">{name} - X/Twitter{}</a>",
        if tweet.retweeted_status.is_some() {
            " 💬 推转"
        } else {
            ""
        }
    );
    if brief {
        return msg;
    }

    let target = if let Some(retweet) = &tweet.retweeted_status {
        &*retweet
    } else {
        tweet
    };

    let mut ranges = Vec::new();
    if let Some(entities) = &target.entities.urls {
        for entity in entities.iter() {
            let (start, end) = entity.indices;
            ranges.push(Range::new(start, end, &entity.expanded_url));
        }
    }
    if let Some(entities) = &target.entities.media {
        for entity in entities.iter() {
            let (start, end) = entity.indices;
            ranges.push(Range::new(start, end, ""));
        }
    }
    if let Some(entities) = &target.entities.user_mentions {
        for entity in entities.iter() {
            let (start, end) = entity.indices;
            let rep = format!(
                "<a href=\"https://x.com/{}\">@{} ({})</a>",
                entity.screen_name, entity.screen_name, entity.name
            );
            ranges.push(Range::new(start, end, rep));
        }
    }
    let text = replace_ranges(&target.display_text(), &ranges);
    let mut text = replace_unsupported_characters(&text);

    // @mention
    // text = regex!(r"([^@]*[^/@]+)@([0-9a-zA-Z_]*)")
    //    .replace_all(&text, r#"${1}<a href="https://x.com/$2">@$2</a>"#)
    //    .to_string();

    if regex!(r"暗号|暗语").is_match(&text)
        && regex!(r"t\.me|通道|直通|领取|联系|渠道|进群|飞机").is_match(&text)
    {
        text = format!("\u{26a0}推文内容疑似推广诈骗，请注意甄别\n\n{text}");
    }

    if let Some(retweet) = &tweet.retweeted_status {
        text = format!(
            "🔁 <a href=\"https://x.com/{}\">{}</a>:\n{}",
            &retweet.author.screen_name, &retweet.author.name, text
        );
    }

    match Timestamp::strptime("%a %b %d %H:%M:%S %z %Y", &tweet.created_at) {
        Ok(created_at) => {
            text.push('\n');
            text.push_str(&created_at.strftime("%Y-%m-%d %H:%M:%S").to_string());
        }
        Err(e) => {
            error!("created_at {} 解析失败: {e}", &tweet.created_at);
        }
    }

    if text.is_empty() {
        msg
    } else {
        format!("{msg}:\n<blockquote expandable>{text}</blockquote>")
    }
}

fn replace_unsupported_characters(s: &str) -> String {
    s.replace('\u{17b5}', "\\u17b5")
}

fn replace_ranges<'a>(s: &str, ranges: &[Range<'a>]) -> String {
    let mut char_to_byte: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    char_to_byte.push(s.len());

    let mut byte_ranges: Vec<(usize, usize, &Cow<'a, str>)> = ranges
        .iter()
        .filter_map(|range| {
            let byte_start = char_to_byte.get(range.char_start)?;
            let byte_end = char_to_byte.get(range.char_end)?;
            if byte_start > byte_end {
                warn!(
                    "skip invalid range: {}..{}",
                    range.char_start, range.char_end
                );
            }
            Some((*byte_start, *byte_end, &range.replace_with))
        })
        .collect();

    // 确保升序
    byte_ranges.sort_by_key(|&(b, _, _)| b);

    let mut out = String::with_capacity(s.len());
    let mut cursor = 0;
    for (byte_start, byte_end, replace_with) in byte_ranges {
        assert!(byte_start >= cursor, "ranges must not overlap");
        out.push_str(&s[cursor..byte_start]);
        out.push_str(&replace_with);
        cursor = byte_end;
    }
    out.push_str(&s[cursor..]);
    out
}

struct Range<'a> {
    char_start: usize,
    char_end: usize,
    replace_with: Cow<'a, str>,
}

impl<'a> Range<'a> {
    pub fn new(char_start: usize, char_end: usize, replace_with: impl Into<Cow<'a, str>>) -> Self {
        Self {
            char_start,
            char_end,
            replace_with: replace_with.into(),
        }
    }
}
