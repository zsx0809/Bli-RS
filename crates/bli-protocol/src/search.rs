// ==============================================================================
// 搜索（Web 端 WBI 接口 + 热搜 / 联想 / 默认词 / 搜索推荐词）
//
// 实测要点（全部对着线上接口验过，不是凭文档猜的）：
//
// 1. `search/type` 未签名直接返回风控 HTML 页（content-type 是 text/html，
//    reqwest 的 .json() 会报解析错误）。必须走 `get_signed`（WBI）。
//    带上 PiliPlus 的 `platform=pc` / `web_location=1430654` / `origin` 头更稳。
//
// 2. 视频条目的 `title` 含 `<em class="keyword">高亮</em>` 与 HTML 实体（`&amp;` 等），
//    展示前必须清洗成纯文本。`pic` / `upic` 可能是 `//i0.hdslb.com/...`（无协议头），
//    要补 `https:`（Android 禁明文 HTTP）。
//
// 3. 数值字段类型不稳：`play` / `danmaku`（以及 res 里的 `play`）有时是整数，有时
//    是字符串 `"812269"` 甚至 `"--"`；`duration` 是 `"mm:ss"`（分钟可能不补零，如 `"60:1"`）。
//    统一走兼容转换。
//
// 4. `search_type=video` 会混入 `type="ketang"`（课堂/付费课），这类卡片 `bvid` 为空串，
//    播放器只按 bvid 播放，直接过滤掉（与推荐流只留可播普通稿件的策略一致）。
//
// 5. `numResults` / `numPages` 会虚标（冷门词也标 1000 条 / 50 页，超出页码仍返回内容），
//    翻页是否有更多交给调用方按「本页过滤+去重后的有效新增条数」判断。
//
// 6. UP 主搜索 `search_type=bili_user` 返回 `uname` / `fans` / `videos` / `upic` /
//    `usign` / `level` / `official_verify`，并内嵌最多 3 条代表投稿 `res`（含可播 bvid）。
//    注：`/x/space/wbi/arc/search`（UP 主投稿列表）实测触发 -352 风控，不可用；
//    因此 UP 主卡片支持「搜索 TA 的视频」以及点击其代表投稿直接播放。
// ==============================================================================

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api;
use crate::client::BiliClient;
use crate::{Error, Result};

/// 视频搜索排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoOrder {
    /// 综合排序
    Default,
    /// 最多点击（播放）
    Click,
    /// 最新发布
    Pubdate,
    /// 最多弹幕
    Danmaku,
    /// 最多收藏
    Stow,
}

impl VideoOrder {
    pub fn as_api_str(self) -> &'static str {
        match self {
            VideoOrder::Default => "totalrank",
            VideoOrder::Click => "click",
            VideoOrder::Pubdate => "pubdate",
            VideoOrder::Danmaku => "dm",
            VideoOrder::Stow => "stow",
        }
    }
}

/// 一条可播放的搜索结果视频。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchVideo {
    pub aid: i64,
    pub bvid: String,
    pub title: String,
    pub author: String,
    pub mid: i64,
    pub cover_url: String,
    /// 秒
    pub duration: i64,
    pub view_text: String,
    pub danmaku_text: String,
    /// 分区名（如「单机游戏」），可为空
    pub typename: String,
    /// 相对发布时间（如「3天前」「2026-12」），可为空
    pub pubdate_text: String,
}

/// 视频搜索一页结果。
#[derive(Debug, Clone, Default)]
pub struct VideoSearchPage {
    pub items: Vec<SearchVideo>,
    /// 服务端原始返回条数（过滤 ketang/空 bvid 之前）
    pub raw_count: usize,
}

/// 一位 UP 主搜索结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchUser {
    pub mid: i64,
    pub uname: String,
    pub face_url: String,
    pub fans_text: String,
    pub videos: i64,
    pub level: i64,
    /// 认证描述（如「bilibili 知名游戏UP主」），无认证为空串
    pub verify_desc: String,
    pub sign: String,
    pub is_live: bool,
    /// 服务端内嵌的代表投稿（通常 0~3 条），可直接点开播放
    pub rep_bvid: String,
    pub rep_title: String,
}

#[derive(Debug, Clone, Default)]
pub struct UserSearchPage {
    pub items: Vec<SearchUser>,
    pub raw_count: usize,
}

/// 热搜榜单项。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotKeyword {
    pub keyword: String,
    pub show_name: String,
    /// 角标图标 URL（热/新等），已转 https，可为空
    pub icon_url: String,
}

impl BiliClient {
    /// 搜索视频（WBI 签名）。
    ///
    /// `duration`：0 全部，1 10分钟以下，2 10-30分钟，3 30-60分钟，4 60分钟以上。
    /// `tids`：分区 id，0 全部。
    pub async fn search_videos(
        &self,
        keyword: &str,
        page: u32,
        order: VideoOrder,
        duration: u32,
        tids: u32,
    ) -> Result<VideoSearchPage> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(VideoSearchPage::default());
        }

        let mut params = BTreeMap::new();
        params.insert("search_type".into(), "video".into());
        params.insert("keyword".into(), keyword.to_string());
        params.insert("page".into(), page.max(1).to_string());
        params.insert("page_size".into(), "20".into());
        params.insert("order".into(), order.as_api_str().into());
        if duration > 0 {
            params.insert("duration".into(), duration.to_string());
        }
        if tids > 0 {
            params.insert("tids".into(), tids.to_string());
        }
        // PiliPlus 对齐参数：显著降低触发风控 HTML 页的概率
        params.insert("platform".into(), "pc".into());
        params.insert("web_location".into(), "1430654".into());

        let json = self
            .get_search_signed(api::SEARCH_BY_TYPE, params, keyword)
            .await?;
        Ok(parse_video_page(&json))
    }

    /// 搜索 UP 主（`search_type=bili_user`）。
    pub async fn search_users(&self, keyword: &str, page: u32) -> Result<UserSearchPage> {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Ok(UserSearchPage::default());
        }

        let mut params = BTreeMap::new();
        params.insert("search_type".into(), "bili_user".into());
        params.insert("keyword".into(), keyword.to_string());
        params.insert("page".into(), page.max(1).to_string());
        params.insert("page_size".into(), "20".into());
        params.insert("platform".into(), "pc".into());
        params.insert("web_location".into(), "1430654".into());

        let json = self
            .get_search_signed(api::SEARCH_BY_TYPE, params, keyword)
            .await?;
        Ok(parse_user_page(&json))
    }

    /// 搜索联想词。
    ///
    /// 注意响应里 `name` 带 `<em>` 标签，`value` / `term` 是干净原文 —— 取 `value`。
    pub async fn search_suggest(&self, term: &str) -> Result<Vec<String>> {
        let term = term.trim();
        if term.is_empty() {
            return Ok(Vec::new());
        }
        let mut params = BTreeMap::new();
        params.insert("term".into(), term.to_string());
        params.insert("highlight".into(), "0".into());
        params.insert("spmid".into(), "333.1365".into());
        params.insert("web_location".into(), "333.1365".into());

        // 实测：suggest 接口对「没有联想结果的词」返回 HTTP 200 + {"code":3,"message":"3"}，
        // 代表 0 条联想，不是接口错误。单独处理避免误报失败。
        match self.get_signed(api::SEARCH_SUGGEST, params).await {
            Ok(json) => Ok(parse_suggest(&json)),
            Err(Error::Api { code: 3, .. }) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// 默认搜索词（搜索框占位提示）。失败时返回 Err，由调用方决定兜底文案。
    pub async fn search_default_keyword(&self) -> Result<String> {
        let params = BTreeMap::new();
        let json = self.get_signed(api::SEARCH_DEFAULT, params).await?;
        Ok(json["data"]["name"].as_str().unwrap_or("").trim().to_string())
    }

    /// 热搜榜（置顶 `top_list` 在前，`list` 在后，按 keyword 去重）。
    pub async fn search_hot_keywords(&self, limit: u32) -> Result<Vec<HotKeyword>> {
        let limit = limit.clamp(1, 50);
        let mut params = BTreeMap::new();
        params.insert("limit".into(), limit.to_string());
        let url = api::HOTWORD_URL.to_string();
        let headers = [
            ("user-agent", api::BROWSER_UA_PC.to_string()),
            ("referer", api::REFERER.to_string()),
        ];
        let json = self.get_with_headers(&url, &params, &headers).await?;
        Ok(parse_hot_keywords(&json))
    }

    /// 搜索推荐词（App 端 `/x/v2/search/recommend`，带 appsign）。
    ///
    /// 作为搜索页「猜你想搜」的数据源；与热搜榜互补，避免满屏都是新闻热点。
    pub async fn search_recommend_keywords(&self, limit: usize) -> Result<Vec<String>> {
        let mut params = BTreeMap::new();
        params.insert("build".into(), "8430300".into());
        params.insert("channel".into(), "master".into());
        params.insert("version".into(), "8.43.0".into());
        params.insert("c_locale".into(), "zh_CN".into());
        params.insert("mobi_app".into(), "android".into());
        params.insert("platform".into(), "android".into());
        params.insert("s_locale".into(), "zh_CN".into());
        params.insert("from".into(), "2".into());
        self.app_sign(&mut params);

        let url = format!("{}{}", api::APP_BASE_URL, api::APP_SEARCH_RECOMMEND);
        let headers = [
            ("user-agent", api::APP_UA.to_string()),
            ("app-key", "android64".to_string()),
            ("env", "prod".to_string()),
            ("buvid", self.effective_buvid()),
        ];
        let json = self.get_app(&url, &params, &headers).await?;
        Ok(parse_recommend_keywords(&json, limit))
    }

    /// 搜索接口专用签名 GET：带 `search.bilibili.com` Referer / Origin，
    /// 并检查风控 `v_voucher` 信号。
    async fn get_search_signed(
        &self,
        path: &str,
        mut params: BTreeMap<String, String>,
        keyword: &str,
    ) -> Result<Value> {
        let key = self.mixin_key().await?;
        crate::wbi::sign_with_key(&mut params, &key);
        let url = format!("{}{}", api::API_BASE_URL, path);
        let referer = format!(
            "https://search.bilibili.com/all?keyword={}",
            url_encode_simple(keyword)
        );

        let headers = [
            ("user-agent", api::BROWSER_UA_PC.to_string()),
            ("origin", "https://search.bilibili.com".to_string()),
            ("referer", referer),
        ];
        let json = self.get_with_headers(&url, &params, &headers).await?;

        // 风控验证信号（PiliPlus 同样检查 v_voucher）
        if let Some(v) = json["data"]["v_voucher"].as_str() {
            if !v.is_empty() {
                return Err(Error::Api {
                    code: -352,
                    message: "触发搜索风控，请稍后重试".into(),
                });
            }
        }
        Ok(json)
    }
}

// ==============================================================================
// 解析与清洗（纯函数，便于独立单测）
// ==============================================================================

fn parse_video_page(json: &Value) -> VideoSearchPage {
    let raw_list = json["data"]["result"].as_array();
    let raw_count = raw_list.map(|a| a.len()).unwrap_or(0);
    let mut items = Vec::new();

    if let Some(list) = raw_list {
        for raw in list {
            if let Some(v) = parse_search_video(raw) {
                items.push(v);
            }
        }
    }
    VideoSearchPage { items, raw_count }
}

fn parse_search_video(raw: &Value) -> Option<SearchVideo> {
    let bvid = raw["bvid"].as_str().unwrap_or("").trim().to_string();
    // 过滤 ketang（课堂，bvid 为空）、广告或无稿件条目
    if bvid.is_empty() {
        return None;
    }
    let item_type = raw["type"].as_str().unwrap_or("video");
    if item_type != "video" && item_type != "media_bangumi" {
        if item_type == "ketang" {
            return None;
        }
    }

    let aid = raw["aid"].as_i64().unwrap_or(0);
    let title = clean_text(raw["title"].as_str().unwrap_or(""));
    let author = clean_text(raw["author"].as_str().unwrap_or(""));
    let mid = raw["mid"].as_i64().unwrap_or(0);
    let cover_url = normalize_img_url(raw["pic"].as_str().unwrap_or(""));
    let duration = parse_duration_secs(&raw["duration"]);
    let view_text = format_count(to_i64_flex(&raw["play"]).unwrap_or(0));
    let danmaku_text = format_count(
        to_i64_flex(&raw["danmaku"])
            .or_else(|| to_i64_flex(&raw["video_review"]))
            .unwrap_or(0),
    );
    let typename = clean_text(raw["typename"].as_str().unwrap_or(""));
    let pubdate_text = format_pubdate(raw["pubdate"].as_i64().unwrap_or(0));

    Some(SearchVideo {
        aid,
        bvid,
        title,
        author,
        mid,
        cover_url,
        duration,
        view_text,
        danmaku_text,
        typename,
        pubdate_text,
    })
}

fn parse_user_page(json: &Value) -> UserSearchPage {
    let raw_list = json["data"]["result"].as_array();
    let raw_count = raw_list.map(|a| a.len()).unwrap_or(0);
    let mut items = Vec::new();
    if let Some(list) = raw_list {
        for raw in list {
            if let Some(u) = parse_search_user(raw) {
                items.push(u);
            }
        }
    }
    UserSearchPage { items, raw_count }
}

fn parse_search_user(raw: &Value) -> Option<SearchUser> {
    let mid = raw["mid"].as_i64()?;
    if mid <= 0 {
        return None;
    }
    let uname = clean_text(raw["uname"].as_str().unwrap_or(""));
    if uname.is_empty() {
        return None;
    }
    let verify_desc = raw["official_verify"]["desc"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| raw["verify_info"].as_str().filter(|s| !s.trim().is_empty()))
        .map(clean_text)
        .unwrap_or_default();

    // 内嵌代表投稿 res[0]（排除付费/充电专属）
    let rep = raw["res"].as_array().and_then(|arr| {
        arr.iter().find(|r| {
            r["bvid"].as_str().map(|s| !s.is_empty()).unwrap_or(false)
                && to_i64_flex(&r["is_pay"]).unwrap_or(0) == 0
                && to_i64_flex(&r["is_charge_video"]).unwrap_or(0) == 0
        })
    });
    let (rep_bvid, rep_title) = match rep {
        Some(r) => (
            r["bvid"].as_str().unwrap_or("").to_string(),
            clean_text(r["title"].as_str().unwrap_or("")),
        ),
        None => (String::new(), String::new()),
    };

    Some(SearchUser {
        mid,
        uname,
        face_url: normalize_img_url(raw["upic"].as_str().unwrap_or("")),
        fans_text: format_count(to_i64_flex(&raw["fans"]).unwrap_or(0)),
        videos: to_i64_flex(&raw["videos"]).unwrap_or(0),
        level: to_i64_flex(&raw["level"]).unwrap_or(0),
        verify_desc,
        sign: clean_text(raw["usign"].as_str().unwrap_or("")),
        is_live: raw["is_live"].as_i64().unwrap_or(0) == 1,
        rep_bvid,
        rep_title,
    })
}

fn parse_suggest(json: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(tags) = json["data"]["result"]["tag"].as_array() {
        for tag in tags {
            // value 是干净文本，name 带 <em> 标签
            let s = tag["value"]
                .as_str()
                .or_else(|| tag["term"].as_str())
                .map(clean_text)
                .unwrap_or_default();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

fn parse_recommend_keywords(json: &Value, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(list) = json["data"]["list"].as_array() {
        for item in list {
            if let Some(kw) = item["keyword"].as_str().or_else(|| item["title"].as_str()) {
                let kw = clean_text(kw);
                if !kw.is_empty() && !out.contains(&kw) {
                    out.push(kw);
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
    }
    out
}

fn parse_hot_keywords(json: &Value) -> Vec<HotKeyword> {
    let mut out: Vec<HotKeyword> = Vec::new();
    let push_from = |list: &Value, out: &mut Vec<HotKeyword>| {
        if let Some(arr) = list.as_array() {
            for it in arr {
                let keyword = it["keyword"].as_str().unwrap_or("").trim().to_string();
                if keyword.is_empty() || out.iter().any(|k| k.keyword == keyword) {
                    continue;
                }
                let show_name = it["show_name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(clean_text)
                    .unwrap_or_else(|| keyword.clone());
                out.push(HotKeyword {
                    keyword,
                    show_name,
                    icon_url: normalize_img_url(it["icon"].as_str().unwrap_or("")),
                });
            }
        }
    };
    // 注意：s.search.bilibili.com/main/hotword 的 list / top_list 直接在**根层级**，
    // 不在 data 下（实测根字段：code / list / top_list / seid / timestamp ...）。
    push_from(&json["top_list"], &mut out);
    push_from(&json["list"], &mut out);
    out
}

/// 去掉 `<em>` 等 HTML 标签并解码常见实体。
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    decode_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(end) = after.find(';') {
            if end <= 12 {
                let ent = &after[1..end];
                let decoded = match ent {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => {
                        if let Some(hex) =
                            ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                        {
                            u32::from_str_radix(hex, 16)
                                .ok()
                                .and_then(char::from_u32)
                        } else if let Some(dec) = ent.strip_prefix('#') {
                            dec.parse::<u32>().ok().and_then(char::from_u32)
                        } else {
                            None
                        }
                    }
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

/// 图片 URL 规整：`//i0.hdslb.com/...` → `https://i0.hdslb.com/...`，`http://` → `https://`。
pub fn normalize_img_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some(rest) = s.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = s.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        s.to_string()
    }
}

/// 兼容数字（i64/u64/f64）与字符串（含千分位逗号、`万` 后缀）的数字解析。
fn to_i64_flex(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => {
            let s = s.trim().replace(',', "");
            if s.is_empty() || s == "--" {
                return None;
            }
            if let Some(rest) = s.strip_suffix("万") {
                let base: f64 = rest.trim().parse().ok()?;
                return Some((base * 10_000.0).round() as i64);
            }
            s.parse::<i64>()
                .ok()
                .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
        }
        _ => None,
    }
}

/// `"12:34"` / `"60:1"` / `"1:02:03"` 或秒数 → 秒。
pub fn parse_duration_secs(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or(0).max(0),
        Value::String(s) => {
            let s = s.trim();
            if let Ok(n) = s.parse::<i64>() {
                return n.max(0);
            }
            let mut total = 0i64;
            for part in s.split(':') {
                let n = part.trim().parse::<i64>().unwrap_or(0).max(0);
                total = total * 60 + n;
            }
            total
        }
        _ => 0,
    }
}

fn format_count(n: i64) -> String {
    if n >= 100_000_000 {
        trim_decimal(n as f64 / 100_000_000.0, '亿')
    } else if n >= 10_000 {
        trim_decimal(n as f64 / 10_000.0, '万')
    } else {
        n.to_string()
    }
}

fn trim_decimal(v: f64, unit: char) -> String {
    let rounded = (v * 10.0).round() / 10.0;
    if (rounded - rounded.trunc()).abs() < f64::EPSILON {
        format!("{}{}", rounded.trunc() as i64, unit)
    } else {
        format!("{rounded:.1}{unit}")
    }
}

fn format_pubdate(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(secs);
    let diff = now - secs;
    if diff < 3600 {
        return "刚刚".into();
    }
    if diff < 86400 {
        return format!("{}小时前", diff / 3600);
    }
    if diff < 86400 * 30 {
        return format!("{}天前", diff / 86400);
    }
    let days = secs / 86400;
    let (y, m, _) = civil_from_days(days);
    format!("{y}-{m:02}")
}

/// Howard Hinnant 的 civil_from_days 算法（无 chrono 依赖）。
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn url_encode_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_em_tags_and_entities() {
        assert_eq!(
            clean_text("【<em class=\"keyword\">RUST</em>】A&amp;B &quot;测试&quot; &lt;3&gt;"),
            "【RUST】A&B \"测试\" <3>"
        );
        assert_eq!(clean_text("  <em> 你好 </em> 世界 "), "你好 世界");
        assert_eq!(clean_text("普通标题"), "普通标题");
    }

    #[test]
    fn normalizes_protocol_relative_and_http_urls() {
        assert_eq!(
            normalize_img_url("//i1.hdslb.com/bfs/archive/abc.jpg"),
            "https://i1.hdslb.com/bfs/archive/abc.jpg"
        );
        assert_eq!(
            normalize_img_url("http://i0.hdslb.com/x.jpg"),
            "https://i0.hdslb.com/x.jpg"
        );
        assert_eq!(
            normalize_img_url("https://i0.hdslb.com/x.jpg"),
            "https://i0.hdslb.com/x.jpg"
        );
        assert_eq!(normalize_img_url(""), "");
    }

    #[test]
    fn parses_flexible_numbers_and_durations() {
        assert_eq!(to_i64_flex(&serde_json::json!("812269")), Some(812_269));
        assert_eq!(to_i64_flex(&serde_json::json!(2543905)), Some(2_543_905));
        assert_eq!(to_i64_flex(&serde_json::json!("1.2万")), Some(12_000));
        assert_eq!(to_i64_flex(&serde_json::json!("--")), None);

        assert_eq!(parse_duration_secs(&serde_json::json!("20:17")), 1217);
        assert_eq!(parse_duration_secs(&serde_json::json!("60:1")), 3601);
        assert_eq!(parse_duration_secs(&serde_json::json!("1:02:03")), 3723);
        assert_eq!(parse_duration_secs(&serde_json::json!(754)), 754);
    }

    #[test]
    fn filters_ketang_and_keeps_playable_videos() {
        let page_json = serde_json::json!({
            "code": 0,
            "data": {
                "numResults": 1000,
                "numPages": 50,
                "result": [
                    {
                        "type": "ketang", "aid": 206242083, "bvid": "",
                        "title": "【咨询领福利】Python入门", "author": "某课堂"
                    },
                    {
                        "type": "video", "aid": 170001, "bvid": "BV17x411w7KC",
                        "title": "【<em class=\"keyword\">炮姐</em>】某科学的超电磁炮",
                        "author": "UP主", "mid": 546195,
                        "pic": "//i1.hdslb.com/bfs/archive/abc.jpg",
                        "duration": "04:12", "play": 1234567, "danmaku": "1234",
                        "typename": "动画", "pubdate": 0
                    }
                ]
            }
        });
        let p = parse_video_page(&page_json);
        assert_eq!(p.raw_count, 2);
        assert_eq!(p.items.len(), 1);
        let v = &p.items[0];
        assert_eq!(v.bvid, "BV17x411w7KC");
        assert_eq!(v.title, "【炮姐】某科学的超电磁炮");
        assert_eq!(v.cover_url, "https://i1.hdslb.com/bfs/archive/abc.jpg");
        assert_eq!(v.duration, 252);
        assert_eq!(v.view_text, "123.5万");
        assert_eq!(v.danmaku_text, "1234");
    }

    #[test]
    fn parses_users_with_rep_video_and_verify() {
        let page_json = serde_json::json!({
            "data": {
                "result": [
                    {
                        "mid": 546195, "uname": "老<em>番茄</em>", "upic": "//i0.hdslb.com/face/a.jpg",
                        "fans": 20959653, "videos": 689, "level": 6,
                        "usign": "新浪微博：_老番茄_", "is_live": 0,
                        "official_verify": {"type": 0, "desc": "2025百大UP主"},
                        "res": [
                            {"bvid": "BV17SUvziE6f", "title": "不通关<em>噩梦</em>", "is_pay": 0, "is_charge_video": 0}
                        ]
                    },
                    {
                        "mid": 0, "uname": "无效mid"
                    }
                ]
            }
        });
        let p = parse_user_page(&page_json);
        assert_eq!(p.items.len(), 1);
        let u = &p.items[0];
        assert_eq!(u.uname, "老番茄");
        assert_eq!(u.fans_text, "2096万");
        assert_eq!(u.videos, 689);
        assert_eq!(u.verify_desc, "2025百大UP主");
        assert_eq!(u.rep_bvid, "BV17SUvziE6f");
        assert_eq!(u.rep_title, "不通关噩梦");
        assert!(u.face_url.starts_with("https://"));
    }

    #[test]
    fn parses_suggest_value_not_html_name() {
        let json = serde_json::json!({
            "data": {
                "result": {
                    "tag": [
                        {"value": "rust腐蚀", "name": "<em class=\"suggest_high_light\">rust</em>腐蚀"},
                        {"value": "rust", "name": "<em>rust</em>"},
                        {"value": "rust", "name": "<em>rust</em>"}
                    ]
                }
            }
        });
        assert_eq!(parse_suggest(&json), vec!["rust腐蚀", "rust"]);
    }

    #[test]
    fn parses_hot_keywords_with_dedup_and_https_icon() {
        let json = serde_json::json!({
            "code": 0,
            "top_list": [
                {"keyword": "置顶话题", "show_name": "置顶话题", "icon": ""}
            ],
            "list": [
                {"keyword": "假如复联5有导演剪辑版", "show_name": "假如复联5有导演剪辑版", "icon": "http://i0.hdslb.com/icon.png"},
                {"keyword": "置顶话题", "show_name": "置顶话题"}
            ]
        });
        let list = parse_hot_keywords(&json);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].keyword, "置顶话题");
        assert_eq!(list[1].icon_url, "https://i0.hdslb.com/icon.png");
    }

    #[test]
    fn civil_from_days_epoch_is_1970_01_01() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_357), (2022, 12, 31));
        assert_eq!(civil_from_days(19_358), (2023, 1, 1));
    }
}
