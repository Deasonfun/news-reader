mod feeds;

use axum::{
    Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use feeds::{FEEDS, FeedDef};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::OwnedMutexGuard,
    task::JoinSet,
    time::{Duration, sleep},
};
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

#[derive(Clone, Serialize)]
struct Story {
    title: String,
    link: String,
    description: Option<String>,
    content: Option<String>,
    image_url: Option<String>,
    article_image: Option<ArticleImage>,
    source_name: String,
    category: String,
    pub_date: Option<DateTime<Utc>>,
    fetched_body: Option<String>,
}

#[derive(Clone, Serialize, PartialEq, Eq, Debug)]
struct ArticleImage {
    url: String,
    alt: String,
}

impl Story {
    fn slug(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.link.hash(&mut h);
        let mut slug = format!("{:x}", h.finish());
        slug.truncate(12);
        slug
    }
}

#[derive(Clone)]
struct AppState {
    feed: Arc<Mutex<FeedSnapshot>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    feed_client: Client,
    article_client: Client,
}

#[derive(Default)]
struct FeedSnapshot {
    sources: HashMap<&'static str, Vec<Story>>,
    last_updated: Option<DateTime<Utc>>,
    failed_sources: usize,
}

impl FeedSnapshot {
    fn stories(&self) -> impl Iterator<Item = &Story> {
        FEEDS
            .iter()
            .filter_map(|def| self.sources.get(def.name))
            .flatten()
    }

    fn stories_mut(&mut self) -> impl Iterator<Item = &mut Story> {
        self.sources.values_mut().flatten()
    }

    fn apply_refresh(&mut self, results: Vec<(&'static str, Option<Vec<Story>>)>) {
        self.failed_sources = 0;
        let mut updated = false;

        for (source, result) in results {
            let Some(mut stories) = result else {
                self.failed_sources += 1;
                continue;
            };

            if let Some(previous) = self.sources.get(source) {
                for story in &mut stories {
                    if let Some(old) = previous.iter().find(|old| old.link == story.link) {
                        story.fetched_body.clone_from(&old.fetched_body);
                        story.article_image.clone_from(&old.article_image);
                        if story.image_url.is_none() {
                            story.image_url.clone_from(&old.image_url);
                        }
                    }
                }
            }
            self.sources.insert(source, stories);
            updated = true;
        }

        if updated {
            self.last_updated = Some(Utc::now());
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum StorySort {
    Latest,
    #[default]
    #[serde(other)]
    Ranked,
}

#[derive(Default, Deserialize)]
struct PageQuery {
    category: Option<String>,
    #[serde(default)]
    sort: StorySort,
}

struct ReaderFont {
    id: &'static str,
    label: &'static str,
    stack: &'static str,
}

const READER_FONTS: &[ReaderFont] = &[
    ReaderFont {
        id: "system",
        label: "System default",
        stack: "-apple-system, BlinkMacSystemFont, 'SF Pro Display', 'Segoe UI', sans-serif",
    },
    ReaderFont {
        id: "classic-sans",
        label: "Classic sans",
        stack: "Arial, 'Liberation Sans', sans-serif",
    },
    ReaderFont {
        id: "humanist-sans",
        label: "Humanist sans",
        stack: "'Trebuchet MS', 'IBM Plex Sans', 'Noto Sans', sans-serif",
    },
    ReaderFont {
        id: "classic-serif",
        label: "Classic serif",
        stack: "Georgia, 'Liberation Serif', serif",
    },
    ReaderFont {
        id: "book-serif",
        label: "Book serif",
        stack: "'Palatino Linotype', 'Book Antiqua', Palatino, 'DejaVu Serif', serif",
    },
    ReaderFont {
        id: "monospace",
        label: "Monospace",
        stack: "ui-monospace, SFMono-Regular, Consolas, 'DejaVu Sans Mono', monospace",
    },
];

fn reader_font(id: &str) -> Option<&'static ReaderFont> {
    READER_FONTS.iter().find(|font| font.id == id)
}

const SETTINGS_COOKIE: &str = "news_reader_settings";
const FONT_COOKIE: &str = "news_reader_font";
const HIDDEN_SOURCES_COOKIE: &str = "news_reader_hidden_sources";

struct ReaderSettings {
    show_unsupported: bool,
    open_unsupported: bool,
    hidden_sources: HashSet<String>,
    font: &'static ReaderFont,
}

impl ReaderSettings {
    fn from_headers(headers: &HeaderMap) -> Self {
        let preference = cookie_value(headers, SETTINGS_COOKIE);
        let hidden_sources = cookie_value(headers, HIDDEN_SOURCES_COOKIE)
            .and_then(|value| Url::parse(&format!("http://localhost/?{value}")).ok())
            .map(|url| {
                url.query_pairs()
                    .filter(|(key, _)| key == "off")
                    .map(|(_, name)| name.into_owned())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            show_unsupported: !matches!(preference, Some("00" | "01")),
            open_unsupported: matches!(preference, Some("01" | "11")),
            hidden_sources,
            font: cookie_value(headers, FONT_COOKIE)
                .and_then(reader_font)
                .unwrap_or(&READER_FONTS[0]),
        }
    }

    fn source_enabled(&self, source: &str) -> bool {
        !self.hidden_sources.contains(source)
    }

    fn response_headers(&self) -> HeaderMap {
        let preferences = format!(
            "{}{}",
            u8::from(self.show_unsupported),
            u8::from(self.open_unsupported)
        );
        let mut url = Url::parse("http://localhost/").unwrap();
        {
            let mut query = url.query_pairs_mut();
            for source in FEEDS
                .iter()
                .filter(|source| !self.source_enabled(source.name))
            {
                query.append_pair("off", source.name);
            }
        }
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (SETTINGS_COOKIE, preferences.as_str()),
            (HIDDEN_SOURCES_COOKIE, url.query().unwrap_or_default()),
            (FONT_COOKIE, self.font.id),
        ] {
            let cookie =
                format!("{name}={value}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax");
            headers.append(
                header::SET_COOKIE,
                cookie.parse().expect("valid preferences cookie"),
            );
        }
        headers
    }
}

fn cookie_value<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn feed_url(category: Option<&str>, sort: StorySort) -> String {
    let mut url = Url::parse("http://localhost/").unwrap();
    {
        let mut query = url.query_pairs_mut();
        if let Some(category) = category.filter(|c| !c.is_empty() && *c != "all") {
            query.append_pair("category", category);
        }
        if matches!(sort, StorySort::Latest) {
            query.append_pair("sort", "latest");
        }
    }
    match url.query().filter(|query| !query.is_empty()) {
        Some(query) => format!("/?{query}"),
        None => "/".to_string(),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn p_tag(text: &str) -> String {
    format!("<p class=\"abody-p\">{}</p>", esc(text))
}

fn has_words(text: &str, words: &[&str]) -> bool {
    let lower = text.to_lowercase();

    // Check for multi-word keywords first (exact phrases)
    for kw in words {
        if !kw.contains(' ') {
            continue; // Skip single words - handle separately
        }
        if lower.contains(kw) {
            return true;
        }
    }

    // Split text into individual whole words and check each keyword
    let lower_words: Vec<&str> = lower.split_whitespace().collect();
    for w in &lower_words {
        for kw in words {
            if kw.contains(' ') {
                continue;
            } // Multi-word already checked above
            if *w == kw.trim() {
                return true;
            }
        }
    }
    false
}

fn strip_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    if out.contains('&') {
        // Feed descriptions can contain HTML entities even after their tags are removed.
        out = scraper::Html::parse_fragment(&out)
            .root_element()
            .text()
            .collect();
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn web_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn is_publisher_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|host| {
            FEEDS
                .iter()
                .flat_map(|feed| feed.article_domains)
                .any(|domain| matches_domain(host, domain))
        })
}

fn supports_inline_reading(story: &Story) -> bool {
    web_url(&story.link).is_some_and(|url| {
        is_publisher_url(&url)
            && !url
                .domain()
                .is_some_and(|host| matches_domain(host, "nytimes.com"))
    })
}

fn matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn article_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("NewsReader/0.1")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !is_publisher_url(attempt.url()) {
                attempt.error("invalid article redirect")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .expect("article client configuration")
}

#[derive(Debug)]
enum ArticleUnavailable {
    Unsupported,
    Redirect,
    PublisherStatus(StatusCode),
    Temporary,
    NoText,
}

impl ArticleUnavailable {
    fn message(&self) -> &str {
        match self {
            Self::PublisherStatus(
                StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN,
            ) => {
                "The publisher declined this reader’s request. Open the original to read it on the publisher’s site."
            }
            Self::PublisherStatus(StatusCode::NOT_FOUND | StatusCode::GONE) => {
                "The publisher’s article page is no longer available at this link."
            }
            Self::Unsupported | Self::Redirect => {
                "Open the original to read this article on the publisher’s site."
            }
            error if error.can_retry() => {
                "The reader couldn’t load the full article. You can try again or open the original."
            }
            _ => {
                "The publisher’s page didn’t provide readable article text. Open the original to continue."
            }
        }
    }

    fn can_retry(&self) -> bool {
        match self {
            Self::Temporary => true,
            Self::PublisherStatus(code) => {
                code.is_server_error()
                    || matches!(
                        *code,
                        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                    )
            }
            _ => false,
        }
    }
}

async fn fetch_article_html(
    client: &Client,
    link: &str,
) -> Result<(Url, String), ArticleUnavailable> {
    let url = web_url(link)
        .filter(is_publisher_url)
        .ok_or(ArticleUnavailable::Unsupported)?;
    let response = client.get(url).send().await.map_err(|error| {
        if error.is_redirect() {
            ArticleUnavailable::Redirect
        } else {
            ArticleUnavailable::Temporary
        }
    })?;
    if !response.status().is_success() {
        return Err(ArticleUnavailable::PublisherStatus(response.status()));
    }
    let url = response.url().clone();
    let html = response
        .text()
        .await
        .map_err(|_| ArticleUnavailable::Temporary)?;
    Ok((url, html))
}

fn extract_article_image(
    doc: &scraper::Html,
    base: &Url,
    thumbnail: Option<&str>,
) -> Option<ArticleImage> {
    let resolve = |value: &str| {
        let url = base.join(value).ok()?;
        web_url(url.as_str())
    };

    if let Some(thumbnail) = thumbnail.and_then(web_url) {
        let selector = scraper::Selector::parse("img[srcset]").unwrap();
        for image in doc.select(&selector) {
            // Prefer a responsive source for the same photo the feed selected.
            let candidates: Vec<_> = image
                .value()
                .attr("srcset")
                .unwrap_or_default()
                .split(',')
                .filter_map(|entry| {
                    let (url, width) = entry.trim().rsplit_once(char::is_whitespace)?;
                    Some((
                        resolve(url.trim())?,
                        width.strip_suffix('w')?.parse::<u32>().ok()?,
                    ))
                })
                .collect();
            if candidates.iter().any(|(url, _)| *url == thumbnail)
                && let Some((url, _)) = candidates.into_iter().max_by_key(|(_, width)| *width)
            {
                return Some(ArticleImage {
                    url: url.to_string(),
                    alt: image.value().attr("alt").unwrap_or_default().to_owned(),
                });
            }
        }
    }

    let meta = scraper::Selector::parse("meta[content]").unwrap();
    let metadata: HashMap<_, _> = doc
        .select(&meta)
        .filter_map(|element| {
            let attrs = element.value();
            Some((
                attrs.attr("property").or_else(|| attrs.attr("name"))?,
                attrs.attr("content")?,
            ))
        })
        .collect();
    for (name, alt_name) in [
        ("og:image:secure_url", "og:image:alt"),
        ("og:image", "og:image:alt"),
        ("twitter:image", "twitter:image:alt"),
        ("twitter:image:src", "twitter:image:alt"),
    ] {
        if let Some(url) = metadata
            .get(name)
            .filter(|url| !url.trim().is_empty())
            .and_then(|url| resolve(url))
        {
            return Some(ArticleImage {
                url: url.to_string(),
                alt: metadata
                    .get(alt_name)
                    .copied()
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
    None
}

fn extract_image_from_html(html: &str) -> Option<String> {
    // Use scraper to parse HTML properly (not regex)
    let doc = scraper::Html::parse_fragment(html);

    // 1. Try Open Graph og:image meta tags (highest priority)
    if let Some(url) = extract_meta_tag(&doc, "og:image") {
        return Some(url);
    }

    // 2. Try Twitter image
    if let Some(url) = extract_meta_tag(&doc, "twitter:image") {
        return Some(url);
    }

    // 3. Try structured data (schema.org)
    if let Some(url) = extract_structured_image(&doc) {
        return Some(url);
    }

    // 4. Try specific image selectors (main, featured, cover, hero, etc.)
    let image_selectors = [
        "img[data-src]", // Lazy-loaded images
        "picture img",
        ".featured-image img",
        ".hero-image img",
        ".cover-image img",
        ".main-image img",
        "article img",
        ".story__body img",
        ".post-content img",
        ".entry-content img",
        ".article-body img",
        "img[loading='lazy']",
    ];

    for selector in &image_selectors {
        if let Some(url) = extract_first_image_src(&doc, selector) {
            return Some(url);
        }
    }

    // 5. Try any img tag with valid URL
    if let Some(url) = extract_any_img_url(&doc) {
        return Some(url);
    }

    None
}

fn extract_meta_tag(doc: &scraper::Html, name: &str) -> Option<String> {
    // Try multiple meta tag selectors for og:image / twitter:image
    let selectors = [
        format!("meta[property='{}']", name),
        format!("meta[name='{}']", name),
        format!("meta[content*='{}']", name), // fallback
    ];

    for selector_str in &selectors {
        if let Ok(selector) = scraper::Selector::parse(selector_str) {
            if let Some(el) = doc.select(&selector).next() {
                if let Some(content) = el.value().attr("content") {
                    if content.starts_with("http") && is_valid_image_url(content) {
                        return Some(content.to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_structured_image(doc: &scraper::Html) -> Option<String> {
    // Try schema.org ImageObject or thumbnailUrl
    let selectors = [
        "meta[name='thumbnailUrl']",
        "meta[itemprop='image']",
        "img[itemprop='image']",
        "span[property='og:image']",
    ];

    for selector_str in &selectors {
        if let Ok(selector) = scraper::Selector::parse(selector_str) {
            if let Some(el) = doc.select(&selector).next() {
                // Check content attribute first (meta tags)
                if let Some(content) = el.value().attr("content") {
                    if content.starts_with("http") && is_valid_image_url(content) {
                        return Some(content.to_string());
                    }
                }
                // Check src attribute (img tags)
                if let Some(src) = el.value().attr("src") {
                    if src.starts_with("http") && is_valid_image_url(src) {
                        return Some(src.to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_first_image_src(doc: &scraper::Html, selector: &str) -> Option<String> {
    if let Ok(sel) = scraper::Selector::parse(selector) {
        for el in doc.select(&sel).take(5) {
            // Check first 5 matches
            if let Some(src) = el.value().attr("src") {
                if src.starts_with("http") && is_valid_image_url(src) {
                    return Some(src.to_string());
                }
            }
            // Also check data-src for lazy images
            if let Some(src) = el.value().attr("data-src") {
                if src.starts_with("http") && is_valid_image_url(src) {
                    return Some(src.to_string());
                }
            }
        }
    }
    None
}

fn extract_any_img_url(doc: &scraper::Html) -> Option<String> {
    // Try all img tags, prioritizing those with alt text or larger dimensions
    let mut imgs = doc
        .select(&scraper::Selector::parse("img").unwrap())
        .collect::<Vec<_>>();

    // Prioritize images with width/height attributes (likely main content)
    imgs.sort_by(|a, b| {
        let wa: u32 = a
            .value()
            .attr("width")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let wb: u32 = b
            .value()
            .attr("width")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        wb.cmp(&wa)
    });

    for el in &imgs {
        if let Some(src) = el.value().attr("src") {
            if src.starts_with("http") && is_valid_image_url(src) {
                return Some(src.to_string());
            }
        }
        if let Some(data_src) = el.value().attr("data-src") {
            if data_src.starts_with("http") && is_valid_image_url(data_src) {
                return Some(data_src.to_string());
            }
        }
    }
    None
}

fn is_valid_image_url(value: &str) -> bool {
    let Some(url) = web_url(value) else {
        return false;
    };
    let path = url.path().to_ascii_lowercase();
    // Exclude icons, favicons, and tiny images.
    if path.contains("/icon") || path.contains("/favicon") || path.contains("-32x") {
        return false;
    }
    [
        ".jpg", ".jpeg", ".png", ".webp", ".avif", ".gif", ".svg", ".bmp",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
        || url.query().is_some_and(|query| query.starts_with("image"))
        || ["/images/", "/img/", "/photo/"]
            .iter()
            .any(|part| path.contains(part))
}

fn extract_article_body(doc: &scraper::Html) -> Option<String> {
    let restricted =
        scraper::Selector::parse("meta[itemprop='isAccessibleForFree'][content='false']").unwrap();
    if doc.select(&restricted).next().is_some() {
        return None;
    }

    for selector in [
        "[itemprop='articleBody'], section[name='articleBody'], [data-testid='article-body']",
        ".story__body, .article-body, .post-content, .entry-content",
        "article",
        "main, #main-content, #content",
    ] {
        let selector = scraper::Selector::parse(selector).unwrap();
        for element in doc.select(&selector) {
            let paragraphs = extract_paragraphs(element);
            if !paragraphs.is_empty() {
                return Some(paragraphs);
            }
        }
    }
    None
}

fn extract_paragraphs(element: scraper::ElementRef<'_>) -> String {
    let paragraphs = scraper::Selector::parse("p").unwrap();
    let excluded = scraper::Selector::parse(
        "[hidden], [aria-hidden='true'], dialog, [role='dialog'], aside, nav, header, footer, form",
    )
    .unwrap();
    element
        .select(&paragraphs)
        .filter(|paragraph| {
            !paragraph
                .ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .any(|ancestor| excluded.matches(&ancestor))
        })
        .filter_map(|paragraph| {
            let text = paragraph.text().collect::<String>();
            (!text.trim().is_empty()).then(|| p_tag(text.trim()))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn categorize(s: &Story) -> String {
    let text = format!(
        "{} {} {}",
        s.title,
        s.description.as_deref().unwrap_or(""),
        s.content.as_deref().unwrap_or("")
    );

    if has_words(
        &text,
        &[
            "gaming",
            "gamer",
            "video game",
            "playstation",
            "xbox",
            "nintendo",
            "steam",
            "esports",
            "game review",
        ],
    ) {
        return "Gaming".into();
    }

    if has_words(
        &text,
        &[
            "health",
            "wellness",
            "mental health",
            "nutrition",
            "disease",
            "hospital",
            "patient",
            "diagnosis",
            "treatment",
            "pharmaceutical",
            "drug",
            "obesity",
        ],
    ) {
        return "Health".into();
    }

    if has_words(
        &text,
        &[
            "environmental",
            "climate change",
            "climate",
            "carbon emission",
            "pollution",
            "conservation",
            "deforestation",
            "green energy",
            "sustainability",
            "wildlife",
        ],
    ) {
        return "Environment".into();
    }

    if has_words(
        &text,
        &[
            "politics",
            "election",
            "congress",
            "senate",
            "president",
            "government",
            "policy",
            "campaign",
            "democrat",
            "republican",
            "prime minister",
            "parliament",
            "legislation",
            "war",
            "conflict",
            "military",
            "defense",
            "treaty",
            "sanction",
            "geopolitical",
            "diplomatic",
            "ambassador",
        ],
    ) {
        return "Politics".into();
    }

    if has_words(
        &text,
        &[
            "international",
            "global affairs",
            "united nations",
            "nato",
            "european union",
        ],
    ) {
        return "World".into();
    }

    if has_words(
        &text,
        &[
            "stock market",
            "wall street",
            "earnings call",
            "revenue",
            "inflation rate",
            "federal reserve",
            "interest rate",
            "cryptocurrency",
            "bitcoin",
            "trading",
            "investment fund",
            "banking sector",
            "economic",
            "economy",
            "gdp",
            "unemployment",
        ],
    ) {
        return "Business".into();
    }

    if has_words(
        &text,
        &[
            "science fiction",
            "scientific research",
            "discovery",
            "space mission",
            "mars rover",
            "moon landing",
            "physics",
            "chemistry",
            "biology",
            "genetics",
            "evolution",
            "fossil",
            "asteroid",
        ],
    ) {
        return "Science".into();
    }

    if has_words(
        &text,
        &[
            "movie review",
            "film festival",
            "oscar",
            "grammy",
            "television",
            "streaming series",
            "concert tour",
            "celebrity",
            "box office",
            "award ceremony",
        ],
    ) {
        return "Entertainment".into();
    }

    if has_words(
        &text,
        &[
            "football",
            "soccer",
            "basketball",
            "baseball",
            "tennis",
            "golf",
            "olympic",
            "nfl",
            "nba",
            "mlb",
            "champions league",
            "world cup",
            "cricket",
            "rugby",
            "formula 1",
            "f1 race",
        ],
    ) {
        return "Sports".into();
    }

    if has_words(
        &text,
        &[
            "artificial intelligence",
            "machine learning",
            "deep learning",
            "semiconductor",
            "data breach",
            "cloud computing",
            "quantum computing",
            "robotics",
            "autonomous vehicle",
            "software update",
            "processor chip",
            "app store",
            "smartphone review",
            "silicon valley",
            "tech company",
            "software engineer",
            "tech startup",
            "semiconductor manufacturing",
            "cloud infrastructure",
        ],
    ) {
        return "Technology".into();
    }

    "General".into()
}

fn feed_image(item: &rss::Item, base: &Url, media_prefix: &str) -> Option<String> {
    let resolve = |value: &str| base.join(value).ok().and_then(|url| web_url(url.as_str()));
    if let Some(image) = item
        .enclosure()
        .filter(|e| e.mime_type.starts_with("image/"))
        .and_then(|e| resolve(&e.url))
    {
        return Some(image.to_string());
    }

    let media = item.extensions().get(media_prefix)?;
    let group_media = media
        .get("group")
        .into_iter()
        .flatten()
        .map(|group| group.children());
    for fields in std::iter::once(media).chain(group_media) {
        for field in ["content", "thumbnail"] {
            for element in fields.get(field).into_iter().flatten() {
                let Some(url) = element.attrs().get("url").and_then(|value| resolve(value)) else {
                    continue;
                };
                let is_image = match (
                    element.attrs().get("medium").map(String::as_str),
                    element.attrs().get("type").map(String::as_str),
                ) {
                    (Some(medium), _) => medium == "image",
                    (None, Some(mime)) => mime.starts_with("image/"),
                    (None, None) => field == "thumbnail" || is_valid_image_url(url.as_str()),
                };
                if is_image {
                    return Some(url.to_string());
                }
            }
        }
    }
    None
}

async fn fetch_feed(client: &Client, def: &FeedDef) -> Option<Vec<Story>> {
    let result = async {
        let body = client
            .get(def.url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let channel = rss::Channel::read_from(Cursor::new(body))?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(channel)
    }
    .await;

    let channel = match result {
        Ok(channel) => channel,
        Err(error) => {
            warn!(source = def.name, %error, "Feed refresh failed");
            return None;
        }
    };

    let media_prefix = channel
        .namespaces()
        .iter()
        .find_map(|(prefix, namespace)| {
            matches!(
                namespace.trim_end_matches('/'),
                "http://search.yahoo.com/mrss" | "https://search.yahoo.com/mrss"
            )
            .then_some(prefix.as_str())
        })
        .unwrap_or("media");
    Some(
        channel
            .items()
            .iter()
            .take(20)
            .filter_map(|item| {
                let title = item.title()?.trim();
                if title.is_empty() {
                    return None;
                }
                let link = web_url(item.link()?)?;
                let image_url = feed_image(item, &link, media_prefix);
                let mut story = Story {
                    title: title.to_owned(),
                    link: link.to_string(),
                    description: item.description().map(strip_html),
                    content: item.content().map(strip_html),
                    image_url,
                    article_image: None,
                    source_name: def.name.to_string(),
                    category: String::new(),
                    pub_date: item.pub_date().and_then(parse_publication_date),
                    fetched_body: None,
                };
                story.category = match def.category {
                    Some(category) => category.to_owned(),
                    None => categorize(&story),
                };
                Some(story)
            })
            .collect(),
    )
}

fn parse_publication_date(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(value.trim())
        .or_else(|_| DateTime::parse_from_rfc3339(value.trim()))
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

async fn refresh(state: &AppState, _guard: OwnedMutexGuard<()>) {
    const MAX_CONCURRENT_FEEDS: usize = 8;
    let mut tasks = JoinSet::new();
    let mut pending = FEEDS.iter();
    let mut results = Vec::with_capacity(FEEDS.len());
    for def in pending.by_ref().take(MAX_CONCURRENT_FEEDS) {
        let client = state.feed_client.clone();
        tasks.spawn(async move { (def.name, fetch_feed(&client, def).await) });
    }

    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(result) => results.push(result),
            Err(error) => warn!(%error, "Feed worker failed"),
        }
        if let Some(def) = pending.next() {
            let client = state.feed_client.clone();
            tasks.spawn(async move { (def.name, fetch_feed(&client, def).await) });
        }
    }

    let worker_failures = FEEDS.len() - results.len();
    let mut snapshot = state.feed.lock().unwrap();
    snapshot.apply_refresh(results);
    snapshot.failed_sources += worker_failures;
    info!(
        stories = snapshot.stories().count(),
        failed_sources = snapshot.failed_sources,
        "Feed refresh finished"
    );
}

fn relevance_score(s: &Story, now: DateTime<Utc>) -> i64 {
    let mut score = 0i64;

    if let Some(date) = s.pub_date {
        let age_hours = now.signed_duration_since(date).num_hours();
        if date <= now {
            score += match age_hours {
                0 => 420,
                1..=6 => 360,
                7..=24 => 280,
                25..=48 => 180,
                49..=96 => 90,
                _ => 0,
            };
        }
    }

    // Content quality / completeness
    if s.image_url.is_some() {
        score += 30;
    }
    if s.fetched_body.as_ref().map(|b| b.len()).unwrap_or(0) > 1200 {
        score += 25;
    }
    if s.description.as_ref().map(|d| d.len()).unwrap_or(0) > 140 {
        score += 15;
    }
    if s.content.as_ref().map(|c| c.len()).unwrap_or(0) > 200 {
        score += 15;
    }

    // Category weighting (light touch)
    score += match s.category.as_str() {
        "World" | "Politics" => 25,
        "Business" | "Technology" => 18,
        "Science" | "Health" | "Environment" => 14,
        _ => 8,
    };

    // Keyword boost
    let text = format!(
        "{} {} {}",
        s.title.to_lowercase(),
        s.description.as_deref().unwrap_or("").to_lowercase(),
        s.content.as_deref().unwrap_or("").to_lowercase()
    );
    for kw in [
        "breaking",
        "election",
        "war",
        "conflict",
        "inflation",
        "interest rate",
        "artificial intelligence",
        "cybersecurity",
        "climate",
        "nasa",
        "public health",
    ] {
        if text.contains(kw) {
            score += 8;
        }
    }

    score
}

fn sort_stories(stories: &mut [&Story], sort: StorySort, now: DateTime<Utc>) {
    match sort {
        StorySort::Ranked => {
            stories.sort_by_cached_key(|s| std::cmp::Reverse((relevance_score(s, now), s.pub_date)))
        }
        StorySort::Latest => stories.sort_by_key(|s| std::cmp::Reverse(s.pub_date)),
    }
}

fn time_tag(date: DateTime<Utc>) -> String {
    format!(
        "<time datetime=\"{}\">{}</time>",
        date.to_rfc3339(),
        date.format("%b %-d, %Y %H:%M UTC")
    )
}

const THEME_SCRIPT: &str = r#"function applyTheme(){
    var v=localStorage.getItem('darkMode');
    if(v==='true'||(v===null&&window.matchMedia('(prefers-color-scheme: dark)').matches)){
        document.documentElement.classList.add('dark-mode');
    } else {
        document.documentElement.classList.remove('dark-mode');
    }
}

function toggleTheme(){
    var dark=document.documentElement.classList.toggle('dark-mode');
    localStorage.setItem('darkMode',dark?'true':'false');
    var b=document.getElementById('theme-btn');
    if(b){ b.textContent=dark?'☀ Light':'☾ Dark'; }
}

applyTheme();
window.addEventListener('load',function(){
    var b=document.getElementById('theme-btn');
    if(b){ b.textContent=document.documentElement.classList.contains('dark-mode')?'☀ Light':'☾ Dark'; }
});"#;

fn settings_url(query: &PageQuery) -> String {
    format!(
        "/settings{}",
        &feed_url(query.category.as_deref(), query.sort)[1..]
    )
}

fn render_settings(query: &PageQuery, settings: &ReaderSettings) -> Html<String> {
    const SETTINGS_CSS: &str = r#"
        .settings-page { max-width: 880px; padding-bottom: 48px; }
        .settings-page h1 { font-size: 32px; letter-spacing: -.6px; margin: 6px 0 24px; }
        .settings-group { min-width: 0; border: 0; margin-bottom: 24px; }
        .settings-group legend { font-size: 19px; font-weight: 650; margin-bottom: 10px; }
        .settings-group p { margin: 0 0 12px; }
        .settings-list { background: #fff; border: 1px solid #e5e5ea; border-radius: 12px; overflow: hidden; }
        .setting-row { display: flex; align-items: center; gap: 16px; justify-content: space-between; min-height: 48px; padding: 10px 16px; cursor: pointer; }
        .setting-row + .setting-row { border-top: 1px solid #e5e5ea; }
        .font-select { max-width: 100%; font: inherit; color: inherit; padding: 5px 8px; background: #fff; border: 1px solid #909097; border-radius: 8px; }
        html.dark-mode .font-select { background: #1f2430; border-color: #767680; }
        html.dark-mode { color-scheme: dark; }
        .source-list { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 1px; background: #e5e5ea; }
        .source-list .setting-row { background: #fff; border: 0; }
        .setting-switch { appearance: none; flex: 0 0 auto; width: 40px; height: 24px; position: relative; border: 1px solid #909097; border-radius: 999px; background: #76767d; cursor: pointer; }
        .setting-switch::before { content: ""; position: absolute; top: 2px; left: 2px; width: 18px; height: 18px; background: #fff; border-radius: 50%; }
        .setting-switch:checked { background: #0071e3; border-color: #0071e3; }
        .setting-switch:checked::before { transform: translateX(16px); }
        .setting-switch:focus-visible { outline: 2px solid #0071e3; outline-offset: 3px; }
        .settings-save { position: sticky; bottom: 0; padding: 12px 0; background: #f5f5f7; border-top: 1px solid #e5e5ea; }
        .settings-save button { background: #0066ce; border-color: #0066ce; color: #fff; }
        html.dark-mode .settings-list, html.dark-mode .setting-row, html.dark-mode .settings-save { border-color: #394154; }
        html.dark-mode .source-list { background: #394154; }
        html.dark-mode .settings-list:not(.source-list), html.dark-mode .source-list .setting-row { background: #1b1f27; }
        html.dark-mode .settings-save { background: #111318; }
        html.dark-mode .settings-save button { background: #0066ce; border-color: #0066ce; color: #fff; }
        @media (max-width: 520px) { .source-list { grid-template-columns: 1fr; } }
        @media (forced-colors: active) { .setting-switch { appearance: auto; width: auto; height: auto; } .setting-switch::before { display: none; } }
    "#;
    let mut sources: Vec<_> = FEEDS.iter().collect();
    sources.sort_by_cached_key(|source| source.name.to_ascii_lowercase());
    let mut source_list = String::new();
    for source in sources {
        source_list.push_str(&format!(
            r#"<label class="setting-row">{name}<input class="setting-switch" type="checkbox" role="switch" name="source:{name}" value="true"{checked}></label>"#,
            name = esc(source.name),
            checked = if settings.source_enabled(source.name) { " checked" } else { "" },
        ));
    }

    let mut font_options = String::new();
    for font in READER_FONTS {
        let selected = if font.id == settings.font.id {
            " selected"
        } else {
            ""
        };
        font_options.push_str(&format!(
            r#"<option value="{}"{}>{}</option>"#,
            font.id, selected, font.label,
        ));
    }

    Html(format!(
        r#"<!DOCTYPE html>
        <html lang="en" data-font="{font}"><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width,initial-scale=1.0">
        <title>Settings · News</title><style>{css}{SETTINGS_CSS}</style><script>{THEME_SCRIPT}</script></head>
        <body><nav class="topbar"><div class="ti">
            <a href="{back}" class="logo">News<i>.</i></a>
            <button id="theme-btn" class="ctrl-btn" onclick="toggleTheme()">☾ Dark</button>
        </div></nav>
        <main class="main settings-page">
            <a href="{back}" class="back">← Back to feed</a>
            <h1>Settings</h1>
            <form method="post" action="{action}">
                <fieldset class="settings-group">
                    <legend>Appearance</legend>
                    <div class="settings-list">
                        <label class="setting-row">Font<select class="font-select" id="reader-font" name="font">{font_options}</select></label>
                    </div>
                </fieldset>
                <fieldset class="settings-group">
                    <legend>Article previews</legend>
                    <p>Unsupported articles can be read on the publisher’s site.</p>
                    <div class="settings-list">
                        <label class="setting-row">Show unsupported articles<input class="setting-switch" type="checkbox" role="switch" name="show_unsupported" value="true"{show}></label>
                        <label class="setting-row">Open unsupported articles in browser<input class="setting-switch" type="checkbox" role="switch" name="open_unsupported" value="true"{open}></label>
                    </div>
                </fieldset>
                <fieldset class="settings-group">
                    <legend>Sources</legend>
                    <p>Choose which publishers appear in your feed.</p>
                    <input type="hidden" name="sources_present" value="true">
                    <div class="settings-list source-list">{source_list}</div>
                </fieldset>
                <div class="settings-save"><button class="ctrl-btn" type="submit">Save settings</button></div>
            </form>
        </main>
        <script>
            document.getElementById('reader-font').addEventListener('change', event => {{
                document.documentElement.dataset.font = event.target.value;
            }});
        </script>
        </body></html>"#,
        css = make_css(),
        font = settings.font.id,
        back = esc(&feed_url(query.category.as_deref(), query.sort)),
        action = esc(&settings_url(query)),
        show = if settings.show_unsupported {
            " checked"
        } else {
            ""
        },
        open = if settings.open_unsupported {
            " checked"
        } else {
            ""
        },
    ))
}

const NEWS_CSS: &str = include_str!("news.css");

fn render_masthead(settings_url: &str, extra_actions: &str) -> String {
    format!(
        r#"<header class="topbar">
            <div class="ti news-width">
                <a href="/" class="logo">News<i>.</i></a>
                <div class="masthead-actions">
                    <button id="theme-btn" class="ctrl-btn" onclick="toggleTheme()">☾ Dark</button>
                    <a class="ctrl-btn" href="{settings_url}">Settings</a>
                    {extra_actions}
                </div>
            </div>
        </header>"#,
        settings_url = esc(settings_url),
    )
}

fn render_story_card(story: &Story, settings: &ReaderSettings, featured: bool) -> String {
    let slug = story.slug();
    let image = match &story.image_url {
        Some(url) => {
            let priority = if featured {
                r#"fetchpriority="high""#
            } else {
                r#"loading="lazy""#
            };
            format!(
                r#"<img class="story-photo" src="{}" alt="" {priority}>"#,
                esc(url)
            )
        }
        None => format!(r#"<img class="story-photo lazy-img" alt="" hidden data-story="{slug}">"#),
    };
    let limit = if featured { 320 } else { 200 };
    let description = story
        .description
        .as_deref()
        .filter(|description| !description.trim().is_empty())
        .map(|description| {
            let excerpt: String = description.chars().take(limit).collect();
            let ellipsis = if excerpt.len() < description.len() {
                "…"
            } else {
                ""
            };
            format!(
                r#"<p class="story-summary">{}{ellipsis}</p>"#,
                esc(excerpt.trim_end())
            )
        })
        .unwrap_or_default();
    let date = story
        .pub_date
        .map(|date| format!(r#"<div class="story-time">{}</div>"#, time_tag(date)))
        .unwrap_or_default();

    let (href, attributes, arrow) = if settings.open_unsupported && !supports_inline_reading(story)
    {
        (
            esc(&story.link),
            format!(
                r#" target="_blank" rel="noopener" aria-label="{} (opens on the publisher’s site in a new tab)""#,
                esc(&story.title)
            ),
            r#" <span aria-hidden="true">↗</span>"#,
        )
    } else {
        (format!("/article/{slug}"), String::new(), "")
    };
    let (class, heading) = if featured {
        (" featured-story", "h2")
    } else {
        ("", "h3")
    };

    format!(
        r#"<a class="story-card{class}" href="{href}"{attributes}>
            {image}
            <div class="story-copy">
                <div class="story-kicker"><span class="story-category">{category}</span><span>{source}</span></div>
                <{heading} class="story-title">{title}{arrow}</{heading}>
                {description}{date}
            </div>
        </a>"#,
        category = esc(&story.category),
        source = esc(&story.source_name),
        title = esc(&story.title),
    )
}

fn render_index(
    stories: &[Story],
    cats: &[String],
    query: &PageQuery,
    last_updated: Option<DateTime<Utc>>,
    failed_sources: usize,
    refreshing: bool,
    settings: &ReaderSettings,
) -> Html<String> {
    let current = query
        .category
        .as_deref()
        .filter(|c| !c.is_empty() && *c != "all");
    let mut tabs = String::new();
    for (category, label) in std::iter::once((None, "All"))
        .chain(cats.iter().map(|name| (Some(name.as_str()), name.as_str())))
    {
        let selected = if category == current {
            r#" aria-current="page""#
        } else {
            ""
        };
        tabs.push_str(&format!(
            r#"<a class="category-link" href="{}"{selected}>{}</a>"#,
            esc(&feed_url(category, query.sort)),
            esc(label),
        ));
    }

    let mut sort_links = String::new();
    for (sort, label) in [(StorySort::Ranked, "Ranked"), (StorySort::Latest, "Latest")] {
        let selected = if sort == query.sort {
            r#" aria-current="page""#
        } else {
            ""
        };
        sort_links.push_str(&format!(
            r#"<a class="sort-link" href="{}"{selected}>{label}</a>"#,
            esc(&feed_url(current, sort)),
        ));
    }
    let heading = current.unwrap_or(match query.sort {
        StorySort::Ranked => "Top stories",
        StorySort::Latest => "Latest stories",
    });
    let refresh_action = format!("/refresh{}", &feed_url(current, query.sort)[1..]);
    let refresh_status = match (refreshing, last_updated) {
        (true, _) => "Refreshing feeds…".to_string(),
        (false, Some(date)) => format!("Updated {}", time_tag(date)),
        (false, None) if failed_sources > 0 => "Feeds could not be loaded.".to_string(),
        (false, None) => "Waiting for the first update.".to_string(),
    };
    let refresh_status = if !refreshing && failed_sources > 0 && last_updated.is_some() {
        format!(
            "{refresh_status} · {failed_sources} of {} feeds failed to update",
            FEEDS.len()
        )
    } else {
        refresh_status
    };
    let mut ranked: Vec<&Story> = stories.iter().collect();
    sort_stories(&mut ranked, query.sort, Utc::now());

    let body_content = if ranked.is_empty() {
        if FEEDS
            .iter()
            .all(|source| !settings.source_enabled(source.name))
        {
            format!(
                r#"<div class="home-empty"><h2>All sources are off</h2><p><a href="{}">Choose sources in Settings</a></p></div>"#,
                esc(&settings_url(query))
            )
        } else if current.is_some() {
            r#"<div class="home-empty"><h2>No stories in this category</h2></div>"#.into()
        } else {
            r#"<div class="home-empty"><h2>No stories available</h2></div>"#.into()
        }
    } else {
        // Keep the newest story first in Latest. Ranked can feature a nearby story with a photo.
        let featured_index = match query.sort {
            StorySort::Latest => 0,
            StorySort::Ranked => ranked
                .iter()
                .take(8)
                .position(|story| story.image_url.is_some())
                .unwrap_or(0),
        };
        let featured = render_story_card(ranked.remove(featured_index), settings, true);
        let mut content = format!(r#"<section aria-label="Featured story">{featured}</section>"#);
        if !ranked.is_empty() {
            content.push_str(r#"<section class="more-stories" aria-labelledby="more-stories"><h2 id="more-stories">More stories</h2><div class="story-grid">"#);
            for story in ranked {
                content.push_str(&render_story_card(story, settings, false));
            }
            content.push_str("</div></section>");
        }
        content
    };
    let css = make_css() + NEWS_CSS + include_str!("home.css");
    let refresh_control = format!(
        r#"<form method="post" action="{}"><button type="submit" class="ctrl-btn"{}>⟳ Refresh</button></form>"#,
        esc(&refresh_action),
        if refreshing { " disabled" } else { "" },
    );
    let masthead = render_masthead(&settings_url(query), &refresh_control);
    let page_js = r#"document.addEventListener('DOMContentLoaded', function() {
    if (document.querySelector('[data-refreshing]')) {
        async function checkRefresh() {
            try {
                const response = await fetch('/refresh/status', {cache: 'no-store'});
                if (response.ok && !(await response.json()).refreshing) {
                    window.location.reload();
                    return;
                }
            } catch (error) {
                console.warn('Unable to check feed refresh:', error);
            }
            window.setTimeout(checkRefresh, 2000);
        }
        window.setTimeout(checkRefresh, 1000);
    }

    const lazyImages = document.querySelectorAll('.lazy-img');
    document.querySelectorAll('.story-photo').forEach(img => {
        img.addEventListener('load', () => { img.hidden = false; });
        img.addEventListener('error', () => { img.hidden = true; });
        if (img.hasAttribute('src') && img.complete && !img.naturalWidth) img.hidden = true;
    });
    if (lazyImages.length === 0 || !('IntersectionObserver' in window)) return;

    async function loadImage(img) {
        try {
            const response = await fetch('/article/image/' + encodeURIComponent(img.dataset.story));
            if (!response.ok) return;
            const {url} = await response.json();
            if (url) img.src = url;
        } catch (error) {
            console.warn('Failed to load article image:', error);
        }
    }

    const observer = new IntersectionObserver(entries => {
        entries.forEach(entry => {
            if (!entry.isIntersecting) return;
            observer.unobserve(entry.target);
            loadImage(entry.target.querySelector('.lazy-img'));
        });
    }, {rootMargin: '100px'});

    lazyImages.forEach(img => observer.observe(img.closest('.story-card')));
});

"#;
    Html(format!(
        r#"<!DOCTYPE html>
        <html lang="en" data-font="{font}">
        <head>
            <meta charset="UTF-8">
            <meta name="viewport" content="width=device-width,initial-scale=1.0">
            <title>News</title>
            <style>{css}</style>
            <script>{THEME_SCRIPT}</script><script>{page_js}</script>
        </head>
        <body class="news-page news-home">
            {masthead}
            <nav class="home-categories" aria-label="Categories"><div class="category-track news-width">{tabs}</div></nav>
            <main class="home-content news-width">
                <div class="feed-heading">
                    <div>
                        <h1>{heading}</h1>
                        <p class="feed-status" role="status"{refresh_marker}>{refresh_status}</p>
                    </div>
                    <nav class="sort-links" aria-label="Sort stories">{sort_links}</nav>
                </div>
                {body_content}
            </main>
        </body>
        </html>"#,
        font = settings.font.id,
        heading = esc(heading),
        refresh_marker = if refreshing { " data-refreshing" } else { "" },
    ))
}

fn article_summary(s: &Story) -> String {
    s.content
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            s.description
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
        .map(p_tag)
        .unwrap_or_default()
}

fn article_fallback(s: &Story, error: &ArticleUnavailable) -> String {
    let retry = if error.can_retry() {
        r#"<button type="button" class="ctrl-btn" data-retry-article>Try again</button>"#
    } else {
        ""
    };
    format!(
        r#"{summary}<p class="article-note" role="status">{message}</p>{retry}"#,
        summary = article_summary(s),
        message = esc(error.message()),
    )
}

fn article_image_hint(image: Option<&ArticleImage>) -> String {
    image
        .map(|image| {
            format!(
                r#"<template data-lead-image="{}" data-image-alt="{}"></template>"#,
                esc(&image.url),
                esc(&image.alt),
            )
        })
        .unwrap_or_default()
}

fn render_article(s: &Story, font: &ReaderFont) -> String {
    let image = match &s.image_url {
        Some(url) => format!(
            r#"<img class="article-image" src="{}" alt="" fetchpriority="high">"#,
            esc(url),
        ),
        None => r#"<img class="article-image" alt="" hidden>"#.to_owned(),
    };
    let image_hint = article_image_hint(s.article_image.as_ref());

    let can_fetch = supports_inline_reading(s);
    let body_html = if let Some(body) = &s.fetched_body {
        body.clone()
    } else if can_fetch {
        article_summary(s)
    } else {
        article_fallback(s, &ArticleUnavailable::Unsupported)
    };
    let auto_fetch = if can_fetch && s.fetched_body.is_none() {
        format!(r#" data-article-url="/article/fetch/{}""#, s.slug())
    } else {
        String::new()
    };

    let page_js = r#"document.addEventListener('DOMContentLoaded', () => {
    let image = document.querySelector('.article-image');
    image.addEventListener('error', () => { image.hidden = true; }, {once: true});
    if (image.hasAttribute('src') && image.complete && !image.naturalWidth) image.hidden = true;

    async function showLeadImage(hint) {
        if (!hint) return;
        const url = hint.dataset.leadImage;
        const alt = hint.dataset.imageAlt;
        if (image.src === url) {
            image.alt = alt;
            return;
        }

        const candidate = new Image();
        candidate.className = image.className;
        candidate.alt = alt;
        candidate.src = url;
        const current = image;
        await Promise.all([
            candidate.decode().catch(() => {}),
            current.hasAttribute('src') ? current.decode().catch(() => {}) : Promise.resolve(),
        ]);
        if (candidate.naturalWidth > image.naturalWidth) {
            image.replaceWith(candidate);
            image = candidate;
        }
    }
    showLeadImage(document.querySelector('[data-lead-image]'));

    const body = document.querySelector('[data-article-url]');
    if (!body) return;
    const notice = document.createElement('p');
    notice.className = 'article-note';
    notice.setAttribute('role', 'status');
    const retry = document.createElement('button');
    retry.type = 'button';
    retry.className = 'ctrl-btn';
    retry.textContent = 'Try again';
    retry.addEventListener('click', loadArticle);

    async function loadArticle() {
        body.querySelector('[data-retry-article]')?.remove();
        retry.remove();
        body.querySelector('.article-note')?.remove();
        notice.textContent = 'Loading article text…';
        body.append(notice);
        try {
            const result = await fetch(body.dataset.articleUrl);
            if (!result.ok) throw new Error('Article request failed');
            body.innerHTML = await result.text();
            showLeadImage(body.querySelector('[data-lead-image]'));
        } catch (error) {
            notice.textContent = 'The reader couldn’t load the full article. You can try again or open the original.';
            body.append(retry);
        }
    }

    body.addEventListener('click', event => {
        if (event.target.matches('[data-retry-article]')) loadArticle();
    });
    loadArticle();
});"#;

    format!(
        r#"<!DOCTYPE html>
        <html lang="en" data-font="{font}">
        <head>
            <meta charset="UTF-8">
            <meta name="viewport" content="width=device-width,initial-scale=1.0">
            <title>{title} · News</title>
            <style>{css}</style>
            <script>{THEME_SCRIPT}</script><script>{page_js}</script>
        </head>
        <body class="news-page">
            {masthead}
            <main class="news-width article-shell">
                <article>
                    <header class="article-header">
                        <a class="article-back" href="/"><span aria-hidden="true">←</span> Back to feed</a>
                        <p class="article-category">{category}</p>
                        <h1 class="atitle">{title}</h1>
                        <div class="article-meta">
                            <div class="article-byline"><strong>{source}</strong>{date}</div>
                            <a class="publisher-link" href="{link}" target="_blank" rel="noopener">Read on {source} <span aria-hidden="true">↗</span></a>
                        </div>
                    </header>
                    {image}{image_hint}
                    <section id="article-body" class="article-body" aria-label="Article text"{auto_fetch}>{body_html}</section>
                </article>
            </main>
        </body>
        </html>"#,
        title = esc(&s.title),
        font = font.id,
        css = make_css() + NEWS_CSS + include_str!("article.css"),
        masthead = render_masthead("/settings", ""),
        category = esc(&s.category),
        source = esc(&s.source_name),
        date = s.pub_date.map(time_tag).unwrap_or_default(),
        link = esc(&s.link),
    )
}

fn make_css() -> String {
    let mut css: String = "body{font-family:var(--reader-font,sans-serif);background:#f5f5f7;color:#1d1d1f;line-height:1.5;-webkit-font-smoothing:antialiased;transition:background .2s,color .2s}*{margin:0;padding:0;box-sizing:border-box}.topbar{position:sticky;top:0;z-index:100;background:rgba(245,245,247,.85);backdrop-filter:blur(20px);border-bottom:1px solid #e5e5ea}.ti{max-width:1400px;margin:0 auto;padding:0 24px;height:56px;display:flex;align-items:center;justify-content:space-between}.logo{font-size:22px;font-weight:700;color:#1d1d1f;text-decoration:none;letter-spacing:-.5px}.logo i{color:#0071e3;font-style:normal}.ctrl-btn{font-family:inherit;background:#fff;border:1px solid #e5e5ea;border-radius:10px;padding:8px 12px;font-size:14px;cursor:pointer;color:#1d1d1f}.main{max-width:1400px;margin:0 auto;padding:24px}@media(max-width:768px){.main{padding:16px}}.back{display:inline-flex;align-items:center;gap:6px;color:#0071e3;text-decoration:none;font-weight:500;padding-right:16px}html.dark-mode body{background:#111318;color:#e5e7eb}html.dark-mode .topbar{background:rgba(17,19,24,.88);border-color:#2a2f3a}html.dark-mode .logo{color:#f3f4f6}html.dark-mode .ctrl-btn{background:#1f2430;border-color:#394154;color:#eef2ff}".into();
    for font in READER_FONTS {
        css.push_str(&format!(
            "html[data-font='{}']{{--reader-font:{}}}",
            font.id, font.stack
        ));
    }
    css
}

async fn index_handler(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let settings = ReaderSettings::from_headers(&headers);
    let (stories, cats, last_updated, failed_sources, refreshing) = {
        let feed = state.feed.lock().unwrap();
        let mut cats = HashSet::new();
        let mut seen = HashSet::new();
        let mut stories = Vec::new();
        for story in feed
            .stories()
            .filter(|story| settings.source_enabled(&story.source_name))
            .filter(|story| settings.show_unsupported || supports_inline_reading(story))
            .filter(|story| seen.insert(&story.link))
        {
            cats.insert(story.category.clone());
            match query.category.as_deref() {
                None | Some("" | "all") => stories.push(story.clone()),
                Some(category) if category == story.category => stories.push(story.clone()),
                _ => {}
            }
        }
        let mut cats: Vec<_> = cats.into_iter().collect();
        cats.sort();
        (
            stories,
            cats,
            feed.last_updated,
            feed.failed_sources,
            state.refresh_lock.try_lock().is_err(),
        )
    };

    (
        [
            (header::CACHE_CONTROL, "private, no-cache"),
            (header::VARY, "Cookie"),
        ],
        render_index(
            &stories,
            &cats,
            &query,
            last_updated,
            failed_sources,
            refreshing,
            &settings,
        ),
    )
}

async fn settings_page(Query(query): Query<PageQuery>, headers: HeaderMap) -> impl IntoResponse {
    (
        [
            (header::CACHE_CONTROL, "private, no-cache"),
            (header::VARY, "Cookie"),
        ],
        render_settings(&query, &ReaderSettings::from_headers(&headers)),
    )
}

async fn save_settings(
    Query(query): Query<PageQuery>,
    headers: HeaderMap,
    Form(values): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let checked = |key: &str| values.get(key).is_some_and(|value| value == "true");
    let mut settings = ReaderSettings::from_headers(&headers);
    settings.show_unsupported = checked("show_unsupported");
    settings.open_unsupported = checked("open_unsupported");
    if let Some(font) = values.get("font").and_then(|id| reader_font(id)) {
        settings.font = font;
    }
    if checked("sources_present") {
        settings.hidden_sources = FEEDS
            .iter()
            .filter(|source| !checked(&format!("source:{}", source.name)))
            .map(|source| source.name.to_owned())
            .collect();
    }
    (
        settings.response_headers(),
        Redirect::to(&feed_url(query.category.as_deref(), query.sort)),
    )
}

async fn refresh_handler(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> Redirect {
    if let Ok(guard) = state.refresh_lock.clone().try_lock_owned() {
        tokio::spawn(async move { refresh(&state, guard).await });
    }
    Redirect::to(&feed_url(query.category.as_deref(), query.sort))
}

async fn refresh_status(State(state): State<AppState>) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "refreshing": state.refresh_lock.try_lock().is_err() }))
}

async fn article_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let story = state
        .feed
        .lock()
        .unwrap()
        .stories()
        .find(|s| s.slug() == id)
        .cloned();
    match story {
        Some(s) => (
            [
                (header::CACHE_CONTROL, "private, no-cache"),
                (header::VARY, "Cookie"),
            ],
            Html(render_article(
                &s,
                ReaderSettings::from_headers(&headers).font,
            )),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Html("<h1>Not Found</h1><a href='/'>Back</a>"),
        )
            .into_response(),
    }
}

#[axum::debug_handler]
async fn article_image_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<axum::Json<serde_json::Value>, StatusCode> {
    let story = state
        .feed
        .lock()
        .unwrap()
        .stories()
        .find(|s| s.slug() == id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(image) = story.image_url {
        return Ok(axum::Json(serde_json::json!({ "url": image })));
    }

    let (_, html) = fetch_article_html(&state.article_client, &story.link)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let image = extract_image_from_html(&html).ok_or(StatusCode::NOT_FOUND)?;
    let mut feed = state.feed.lock().unwrap();
    for item in feed.stories_mut().filter(|item| item.link == story.link) {
        item.image_url.get_or_insert_with(|| image.clone());
    }
    Ok(axum::Json(serde_json::json!({ "url": image })))
}

async fn fetch_article_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Html<String>, StatusCode> {
    let story = state
        .feed
        .lock()
        .unwrap()
        .stories()
        .find(|s| s.slug() == id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    if !supports_inline_reading(&story) {
        return Ok(Html(article_fallback(
            &story,
            &ArticleUnavailable::Unsupported,
        )));
    }
    if let Some(body) = &story.fetched_body {
        return Ok(Html(format!(
            "{}{body}",
            article_image_hint(story.article_image.as_ref())
        )));
    }

    let (body, image) = match fetch_article_html(&state.article_client, &story.link).await {
        Ok((url, html)) => {
            let doc = scraper::Html::parse_document(&html);
            (
                extract_article_body(&doc).ok_or(ArticleUnavailable::NoText),
                extract_article_image(&doc, &url, story.image_url.as_deref()),
            )
        }
        Err(error) => (Err(error), None),
    };
    if body.is_ok() || image.is_some() {
        let mut feed = state.feed.lock().unwrap();
        for item in feed.stories_mut().filter(|item| item.link == story.link) {
            if let Ok(body) = &body {
                item.fetched_body.get_or_insert_with(|| body.clone());
            }
            if let Some(image) = &image {
                item.article_image.get_or_insert_with(|| image.clone());
            }
        }
    }
    let body = body.unwrap_or_else(|error| {
        info!(
            source = story.source_name,
            story_id = id,
            ?error,
            "Article text unavailable"
        );
        article_fallback(&story, &error)
    });
    Ok(Html(format!(
        "{}{body}",
        article_image_hint(image.as_ref())
    )))
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/settings", get(settings_page).post(save_settings))
        .route("/refresh", post(refresh_handler))
        .route("/refresh/status", get(refresh_status))
        .route("/article/{id}", get(article_handler))
        .route("/article/fetch/{slug}", get(fetch_article_handler))
        .route("/article/image/{id}", get(article_image_handler))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("news=info,axum=warn")),
        )
        .init();
    let state = AppState {
        feed: Arc::new(Mutex::new(FeedSnapshot::default())),
        refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        feed_client: Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("feed client configuration"),
        article_client: article_client(),
    };

    tokio::spawn({
        let s = state.clone();
        async move {
            loop {
                if let Ok(guard) = s.refresh_lock.clone().try_lock_owned() {
                    refresh(&s, guard).await;
                }
                sleep(Duration::from_secs(900)).await;
            }
        }
    });

    let app = router(state);
    info!("Server starting on http://0.0.0.0:3000 (press Ctrl+C to stop)");
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    fn story(title: &str, link: &str, date: &str) -> Story {
        Story {
            title: title.to_owned(),
            link: link.to_owned(),
            description: Some("A useful summary.".to_owned()),
            content: None,
            image_url: None,
            article_image: None,
            source_name: "BBC News".to_owned(),
            category: "World".to_owned(),
            pub_date: parse_publication_date(date),
            fetched_body: None,
        }
    }

    #[test]
    fn article_fetch_allows_only_publisher_web_urls() {
        for (url, expected) in [
            ("https://www.bbc.com/news", true),
            ("https://arstechnica.com/story", true),
            ("http://localhost/", false),
            ("https://example.com/story", false),
            ("https://www.bbc.com.example.com/story", false),
            ("https://www.bbc.com:8443/news", false),
            ("https://account@www.bbc.com/news", false),
        ] {
            assert_eq!(
                web_url(url).is_some_and(|url| is_publisher_url(&url)),
                expected
            );
        }
    }

    #[test]
    fn article_loading_distinguishes_denied_requests_from_temporary_failures() {
        let article = story("Headline", "https://www.nytimes.com/example", "");
        let blocked = article_fallback(
            &article,
            &ArticleUnavailable::PublisherStatus(StatusCode::FORBIDDEN),
        );
        assert!(blocked.contains("A useful summary."));
        assert!(blocked.contains("The publisher declined this reader’s request."));
        assert!(!blocked.contains("data-retry-article"));

        let temporary = article_fallback(
            &article,
            &ArticleUnavailable::PublisherStatus(StatusCode::SERVICE_UNAVAILABLE),
        );
        assert!(temporary.contains("A useful summary."));
        assert!(temporary.contains("data-retry-article"));
        assert!(ArticleUnavailable::PublisherStatus(StatusCode::TOO_MANY_REQUESTS).can_retry());
    }

    #[test]
    fn article_extraction_prefers_public_body_and_skips_restricted_pages() {
        let html = r#"<article>
            <header><p>Article byline</p></header>
            <section name="articleBody">
                <p>First paragraph.</p><aside><p>Newsletter promotion</p></aside>
                <div hidden><p>Hidden content.</p></div><p>Second paragraph.</p>
            </section>
            </article>"#;
        let text = extract_article_body(&scraper::Html::parse_document(html)).unwrap();
        assert_eq!(
            text,
            format!(
                "{}\n{}",
                p_tag("First paragraph."),
                p_tag("Second paragraph.")
            )
        );
        let restricted = format!(r#"<meta itemprop="isAccessibleForFree" content="false">{html}"#);
        assert!(extract_article_body(&scraper::Html::parse_document(&restricted)).is_none());
        assert!(
            extract_article_body(&scraper::Html::parse_document(
                "<body><p>Site-wide notice.</p></body>"
            ))
            .is_none()
        );
    }

    #[test]
    fn article_uses_the_largest_publisher_variant_of_the_feed_photo() {
        let html = r#"
            <meta property="og:image" content="https://cdn.example.com/social.jpg">
            <img src="https://cdn.example.com/unrelated.jpg" srcset="/unrelated.jpg 2400w">
            <img src="https://cdn.example.com/lead-976.jpg"
                 srcset="/lead-240.jpg 240w, /lead-976.jpg 976w, /lead-480.jpg 480w"
                 alt="Publisher’s lead photo">
        "#;
        let doc = scraper::Html::parse_document(html);
        let url = Url::parse("https://cdn.example.com/story").unwrap();
        let image = extract_article_image(&doc, &url, Some("https://cdn.example.com/lead-240.jpg"))
            .unwrap();
        assert_eq!(image.url, "https://cdn.example.com/lead-976.jpg");
        assert_eq!(image.alt, "Publisher’s lead photo");
        assert_eq!(
            extract_article_image(&doc, &url, None).unwrap().url,
            "https://cdn.example.com/social.jpg",
        );
        assert!(
            extract_article_image(
                &scraper::Html::parse_document(
                    r#"<meta property="og:image" content="javascript:alert(1)">"#
                ),
                &url,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn thumbnails_support_media_rss_and_cdn_query_strings() {
        let rss = r#"<rss version="2.0" xmlns:m="http://search.yahoo.com/mrss/">
            <channel><title>Test</title><link>https://www.nytimes.com</link><description>Test feed</description>
            <item><m:content url="https://static01.nyt.com/story.jpg?width=400" medium="image" /></item>
            <item><m:group><m:content url="/clip.mp4" medium="video" />
                <m:thumbnail url="/thumb.avif" /></m:group></item>
            <item><m:content url="/clip.mp4" type="video/mp4" /></item>
            <item><enclosure url="/enclosure.jpg" type="image/jpeg" length="2048" /></item>
            </channel></rss>"#;
        let channel = rss::Channel::read_from(rss.as_bytes()).unwrap();
        let base = Url::parse("https://www.nytimes.com/news/story").unwrap();
        let urls: Vec<_> = channel
            .items()
            .iter()
            .map(|item| feed_image(item, &base, "m"))
            .collect();
        assert_eq!(
            urls[0].as_deref(),
            Some("https://static01.nyt.com/story.jpg?width=400")
        );
        assert_eq!(
            urls[1].as_deref(),
            Some("https://www.nytimes.com/thumb.avif")
        );
        assert_eq!(urls[2], None);
        assert_eq!(
            urls[3].as_deref(),
            Some("https://www.nytimes.com/enclosure.jpg")
        );
        assert_eq!(
            extract_image_from_html(
                r#"<meta property="og:image" content="https://cdn.example.com/story.jpg?w=400">"#
            )
            .as_deref(),
            Some("https://cdn.example.com/story.jpg?w=400"),
        );
    }

    #[test]
    fn refresh_retains_failed_sources_and_cached_article_data() {
        let mut feed = FeedSnapshot::default();
        let mut old = story("Older BBC story", "https://bbc.com/one", "");
        old.fetched_body = Some(p_tag("Cached body"));
        old.image_url = Some("https://bbc.com/image.jpg".to_string());
        old.article_image = Some(ArticleImage {
            url: "https://bbc.com/lead.jpg".to_string(),
            alt: "Lead photo".to_string(),
        });
        let npr = story("NPR story", "https://npr.org/two", "");
        feed.apply_refresh(vec![
            ("BBC News", Some(vec![old.clone()])),
            ("NPR", Some(vec![npr])),
        ]);

        let new = story("Updated headline", &old.link, "");
        feed.apply_refresh(vec![("BBC News", Some(vec![new])), ("NPR", None)]);
        let updated = feed.stories().find(|s| s.link == old.link).unwrap();
        assert_eq!(updated.title, "Updated headline");
        assert_eq!(updated.fetched_body, old.fetched_body);
        assert_eq!(updated.image_url, old.image_url);
        assert_eq!(updated.article_image, old.article_image);
        assert!(feed.stories().any(|s| s.title == "NPR story"));
        assert_eq!(feed.failed_sources, 1);

        let last_success = feed.last_updated;
        feed.apply_refresh(vec![("BBC News", None), ("NPR", None)]);
        assert_eq!(feed.last_updated, last_success);
        assert_eq!(feed.stories().count(), 2);
    }

    #[test]
    fn article_text_stays_escaped_and_unicode_titles_render() {
        let extracted = extract_article_body(&scraper::Html::parse_document(
            "<article><p>&lt;example&gt; &amp; text</p></article>",
        ));
        assert_eq!(
            extracted.as_deref(),
            Some(r#"<p class="abody-p">&lt;example&gt; &amp; text</p>"#)
        );
        assert!(
            extract_article_body(&scraper::Html::parse_document(
                "<article><p> </p></article>"
            ))
            .is_none()
        );

        let title = format!("{}📰", "a".repeat(199));
        let article = story(&title, "https://www.bbc.com/news", "");
        let html = render_article(&article, &READER_FONTS[0]);
        assert!(html.contains(&format!(r#"<h1 class="atitle">{title}</h1>"#)));
    }

    #[tokio::test]
    async fn unsupported_story_settings_persist_and_control_feed_links() {
        let supported = story("BBC headline", "https://www.bbc.com/news/example", "");
        let mut unsupported = story("NYT headline", "https://www.nytimes.com/world/example", "");
        unsupported.source_name = "NYTimes".to_string();
        let bbc_path = format!("/article/{}", supported.slug());
        let nyt_path = format!("/article/{}", unsupported.slug());
        let mut feed = FeedSnapshot::default();
        feed.apply_refresh(vec![
            ("BBC News", Some(vec![supported])),
            ("NYTimes", Some(vec![unsupported])),
        ]);
        let app = router(AppState {
            feed: Arc::new(Mutex::new(feed)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            feed_client: Client::new(),
            article_client: article_client(),
        });

        let response = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let html = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains(r#"href="/settings">Settings</a>"#));
        assert!(html.contains(&nyt_path));
        assert!(html.contains(&bbc_path));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&nyt_path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let html = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains("A useful summary."));
        assert!(html.contains("Read on NYTimes"));
        assert!(!html.contains(" data-article-url="));

        for (form, visible) in [
            ("show_unsupported=true&open_unsupported=true", true),
            ("open_unsupported=true", false),
            ("", false),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/settings?category=World&sort=latest")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(form))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                "/?category=World&sort=latest"
            );
            let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
            let session = cookie.split(';').next().unwrap();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/?category=World&sort=latest")
                        .header(header::COOKIE, session)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.headers()[header::VARY], "Cookie");
            let html = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            assert_eq!(html.contains("NYT headline"), visible);
            assert_eq!(
                html.contains(r#"href="https://www.nytimes.com/world/example" target="_blank""#),
                visible
            );
            assert!(html.contains(&bbc_path));
            assert!(!html.contains(&nyt_path));
        }
    }

    #[tokio::test]
    async fn source_settings_page_saves_browser_preferences() {
        let mut feed = FeedSnapshot::default();
        let bbc = story("BBC headline", "https://www.bbc.com/news/example", "");
        let mut nasa = story("NASA headline", "https://www.nasa.gov/example", "");
        nasa.source_name = "NASA".to_owned();
        nasa.category = "Science".to_owned();
        feed.apply_refresh(vec![
            ("BBC News", Some(vec![bbc])),
            ("NASA", Some(vec![nasa])),
        ]);
        let app = router(AppState {
            feed: Arc::new(Mutex::new(feed)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            feed_client: Client::new(),
            article_client: article_client(),
        });
        let settings_url = "/settings?category=Science&sort=latest";
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(settings_url)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("<h1>Settings</h1>"));
        assert!(html.contains("Show unsupported articles"));
        assert!(html.contains("Open unsupported articles in browser"));
        assert_eq!(html.matches(r#"name="source:"#).count(), FEEDS.len());
        assert!(html.contains(r#"name="source:BBC News" value="true" checked"#));
        assert!(html.contains(r#"href="/?category=Science&amp;sort=latest""#));

        let mut cookie = String::new();
        for enabled in [false, true] {
            let mut form = Url::parse("http://localhost/").unwrap();
            {
                let mut fields = form.query_pairs_mut();
                fields.append_pair("sources_present", "true");
                fields.append_pair("show_unsupported", "true");
                for source in FEEDS
                    .iter()
                    .filter(|source| enabled || source.name != "BBC News")
                {
                    fields.append_pair(&format!("source:{}", source.name), "true");
                }
            }
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(settings_url)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(header::COOKIE, &cookie)
                        .body(Body::from(form.query().unwrap().to_owned()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                "/?category=Science&sort=latest"
            );
            cookie = response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|value| value.to_str().unwrap().split(';').next().unwrap())
                .collect::<Vec<_>>()
                .join("; ");

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/?sort=latest")
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert_eq!(html.contains("BBC headline"), enabled);
            assert_eq!(
                html.contains(r#"href="/?category=World&amp;sort=latest""#),
                enabled
            );
            assert!(html.contains("NASA headline"));

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(settings_url)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let html = std::str::from_utf8(&body).unwrap();
            assert_eq!(
                html.contains(r#"name="source:BBC News" value="true" checked"#),
                enabled
            );
        }
    }

    #[tokio::test]
    async fn font_preference_applies_to_settings_feed_and_articles() {
        let mut feed = FeedSnapshot::default();
        let bbc = story("BBC headline", "https://www.bbc.com/news/example", "");
        let article = format!("/article/{}", bbc.slug());
        feed.apply_refresh(vec![("BBC News", Some(vec![bbc]))]);
        let app = router(AppState {
            feed: Arc::new(Mutex::new(feed)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            feed_client: Client::new(),
            article_client: article_client(),
        });

        let mut cookie = String::new();
        for (value, expected) in [
            ("book-serif", "book-serif"),
            ("unknown", "book-serif"),
            ("system", "system"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/settings?sort=latest")
                        .method("POST")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(header::COOKIE, &cookie)
                        .body(Body::from(format!("show_unsupported=true&font={value}")))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], "/?sort=latest");
            cookie = response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|value| value.to_str().unwrap().split(';').next().unwrap())
                .collect::<Vec<_>>()
                .join("; ");
            assert!(cookie.contains(&format!("{FONT_COOKIE}={expected}")));

            for path in ["/settings", "/", article.as_str()] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.headers()[header::VARY], "Cookie");
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let html = std::str::from_utf8(&body).unwrap();
                assert!(html.contains(&format!(r#"data-font="{expected}""#)));
                if path == "/settings" {
                    assert!(html.contains(&format!(r#"value="{expected}" selected"#)));
                }
            }
        }
    }

    #[test]
    fn homepage_features_one_story_without_reordering_latest() {
        assert_eq!(
            strip_html("<p>Today&apos;s news &amp; analysis.</p>"),
            "Today's news & analysis."
        );
        let now = Utc::now();
        let mut newest = story("Newest headline", "https://www.bbc.com/newest", "");
        newest.pub_date = Some(now - chrono::Duration::minutes(20));
        let mut illustrated = story(
            "Illustrated headline",
            "https://www.bbc.com/illustrated",
            "",
        );
        illustrated.pub_date = Some(now - chrono::Duration::hours(3));
        illustrated.image_url = Some("https://www.bbc.com/photo.jpg".to_owned());
        let stories = [illustrated, newest];
        let settings = ReaderSettings::from_headers(&HeaderMap::new());
        let featured_title = scraper::Selector::parse(".featured-story .story-title").unwrap();
        let grid_titles = scraper::Selector::parse(".story-grid .story-title").unwrap();
        for (sort, featured, remaining) in [
            (StorySort::Ranked, "Illustrated headline", "Newest headline"),
            (StorySort::Latest, "Newest headline", "Illustrated headline"),
        ] {
            let query = PageQuery {
                category: None,
                sort,
            };
            let Html(html) = render_index(&stories, &[], &query, Some(now), 0, false, &settings);
            let document = scraper::Html::parse_document(&html);
            let featured_titles: Vec<_> = document
                .select(&featured_title)
                .map(|title| title.text().collect::<String>())
                .collect();
            let remaining_titles: Vec<_> = document
                .select(&grid_titles)
                .map(|title| title.text().collect::<String>())
                .collect();
            assert_eq!(featured_titles, [featured]);
            assert_eq!(remaining_titles, [remaining]);
        }
    }

    #[tokio::test]
    async fn routes_preserve_sort_on_refresh_and_keep_unavailable_article_summary() {
        let older = story(
            "Older article",
            "https://example.com/older",
            "2026-12-22T14:00:00+02:00",
        );
        let newer = story(
            "Newer article",
            "https://example.com/newer",
            "Tue, 22 Dec 2026 13:00:00 +0000",
        );
        let undated = story("Undated article", "https://example.com/undated", "");
        let slug = newer.slug();
        let mut feed = FeedSnapshot::default();
        feed.apply_refresh(vec![("BBC News", Some(vec![older, undated, newer]))]);
        let state = AppState {
            feed: Arc::new(Mutex::new(feed)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            feed_client: Client::new(),
            article_client: article_client(),
        };
        let active_refresh = state.refresh_lock.clone().lock_owned().await;
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/?category=World&sort=latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.find("Newer article").unwrap() < html.find("Older article").unwrap());
        assert!(html.find("Older article").unwrap() < html.find("Undated article").unwrap());
        assert!(html.contains("data-refreshing"));
        assert!(html.contains("/refresh?category=World&amp;sort=latest"));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/refresh?category=World&sort=latest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            "/?category=World&sort=latest"
        );
        drop(active_refresh);

        let response = app
            .oneshot(
                Request::builder()
                    .uri(format!("/article/fetch/{slug}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("A useful summary."));
        assert!(html.contains("Open the original to read this article on the publisher’s site."));
    }
}
