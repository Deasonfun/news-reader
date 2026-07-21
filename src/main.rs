use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use tokio::time::{Duration, sleep};
use tower_http::trace::TraceLayer;
use chrono::{DateTime, Utc};
use tracing::{info, warn};

#[derive(Clone, Serialize)]
struct Story {
    title: String,
    link: String,
    description: Option<String>,
    content: Option<String>,
    image_url: Option<String>,
    source_name: String,
    category: String,
    pub_date: Option<String>,
    fetched_body: Option<String>,
}

impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            stories: self.stories.clone(),
        }
    }
}

impl Story {
    fn slug(&self) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.link.hash(&mut h);
        format!("{:x}", h.finish())[..12].to_string()
    }
}

struct AppState {
    stories: Arc<Mutex<Vec<Story>>>,
}

#[derive(Deserialize)]
struct PageQuery {
    category: Option<String>,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn p_tag(text: &str) -> String {
    let mut s = String::with_capacity(text.len() + 25);
    s.push('<');
    s.push_str("p class=\"abody-p\">");
    s.push_str(text);
    s.push('<');
    s.push('/');
    s.push('p');
    s.push('>');
    s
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
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract image URL from article HTML page.
/// Uses scraper for proper HTML parsing instead of regex.
pub async fn extract_article_image(url: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36")
        .build()
        .ok()?;

    match client.get(url).send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                return None;
            }
            let html = resp.text().await.ok()?;
            extract_image_from_html(&html)
        }
        Err(_) => None,
    }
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

fn is_valid_image_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    // Exclude icons, favicons, tiny images
    if lower.contains("/icon") || lower.contains("/favicon") || lower.contains("-32x") {
        return false;
    }
    // Accept common image extensions or URL patterns
    [".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg", ".bmp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
        || lower.contains("?image")
        || lower.contains("/images/")
        || lower.contains("/img/")
        || lower.contains("/photo/")
}

async fn fetch_article_body(url: &str) -> String {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .build()
        .unwrap_or_default();

    match client.get(url).send().await {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                return p_tag(&format!("Failed to fetch article (HTTP {}).", status));
            }
            match resp.text().await {
                Ok(html) => {
                    let doc = scraper::Html::parse_fragment(&html);

                    // Ars Technica specific selectors
                    if url.contains("arstechnica.com") {
                        let arstechnica_selectors =
                            ["article", ".story__body", ".article-body", "#main-content"];
                        for sel in &arstechnica_selectors {
                            if let Some(el) = scraper::Selector::parse(sel)
                                .ok()
                                .and_then(|s| doc.select(&s).next())
                            {
                                return extract_paragraphs(scraper::Html::parse_fragment(
                                    &el.html(),
                                ));
                            }
                        }
                    }

                    // Generic selectors
                    let selector = scraper::Selector::parse(
                        "article, main, .article-body, .post-content, #content, .entry-content",
                    )
                    .unwrap();

                    if let Some(el) = doc.select(&selector).next() {
                        extract_paragraphs(scraper::Html::parse_fragment(&el.html()))
                    } else {
                        // Last resort: try to get all substantial paragraphs from the whole page
                        extract_all_substantial_paragraphs(&doc)
                    }
                }
                Err(_e) => p_tag("Failed to read article content."),
            }
        }
        Err(_e) => p_tag("Failed to fetch article body."),
    }
}

fn extract_all_substantial_paragraphs(doc: &scraper::Html) -> String {
    doc.select(&scraper::Selector::parse("p").unwrap())
        .filter_map(|el| {
            let text = el.text().collect::<String>();
            if !text.trim().is_empty() && text.trim().len() > 50 {
                Some(p_tag(&text))
            } else {
                None
            }
        })
        .collect::<Vec<String>>()
        .join("\n")
}

fn extract_paragraphs(doc: scraper::Html) -> String {
    doc.select(&scraper::Selector::parse("p").unwrap())
        .filter_map(|el| {
            let text = el.text().collect::<String>();
            if !text.trim().is_empty() && text.trim().len() > 50 {
                Some(p_tag(&text))
            } else {
                None
            }
        })
        .collect::<Vec<String>>()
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

fn cat_color(cat: &str) -> (&'static str, &'static str) {
    match cat {
        "Gaming" => ("#9b59b6", "#f4ecf7"),
        "Health" => ("#e74c3c", "#fde8e6"),
        "Environment" => ("#27ae60", "#eafaf1"),
        "World" => ("#2980b9", "#ebf5fb"),
        "Technology" => ("#0071e3", "#e8f0fe"),
        "Business" => ("#34c759", "#d3f9db"),
        "Science" => ("#af52de", "#f3e8ff"),
        "Sports" => ("#ff9500", "#fff3e0"),
        "Entertainment" => ("#ff3b30", "#ffebe9"),
        "Politics" => ("#5856d6", "#eae6ff"),
        _ => ("#8e8e93", "#f2f2f7"),
    }
}

struct FeedDef {
    url: &'static str,
    name: &'static str,
}
fn feed_defs() -> Vec<FeedDef> {
    vec![
        FeedDef { url: "https://www.bbc.co.uk/news/rss.xml", name: "BBC News" },
        FeedDef { url: "https://feeds.arstechnica.com/arstechnica/index", name: "Ars Technica" },
        FeedDef { url: "https://feeds.bbci.co.uk/news/world/rss.xml", name: "BBC World" },
        FeedDef { url: "https://feeds.feedburner.com/TechCrunch/", name: "TechCrunch" },
        // Additional publications
        // Replaced failing sources with alternative stable feeds
        FeedDef { url: "https://www.cbsnews.com/latest/rss/main", name: "CBS News" },
        FeedDef { url: "https://rss.nytimes.com/services/xml/rss/nyt/HomePage.xml", name: "NYTimes" },
        FeedDef { url: "https://www.wired.com/feed/rss", name: "Wired" },
        FeedDef { url: "https://www.theguardian.com/world/rss", name: "The Guardian" },
        FeedDef { url: "https://feeds.npr.org/1001/rss.xml", name: "NPR" },
        FeedDef { url: "https://www.aljazeera.com/xml/rss/all.xml", name: "Al Jazeera" },
    ]
}

async fn fetch_feed(client: &reqwest::Client, def: &FeedDef) -> Vec<Story> {
    match client.get(def.url).send().await {
        Ok(resp) => match resp.text().await {
            Ok(body) => match rss::Channel::read_from(Cursor::new(&body)) {
                Ok(ch) => ch
                    .items()
                    .iter()
                    .take(20)
                    .filter_map(|item| {
                        let title = item.title().map(|s| s.trim()).unwrap_or("");
                        if title.is_empty() {
                            return None;
                        }
                        let desc = item.description().map(strip_html);
                        let content = item.content().map(strip_html);
                        let img = match item.enclosure() {
                            Some(e)
                                if e.mime_type.starts_with("image/")
                                    && e.length.parse::<u64>().unwrap_or(0) > 1000 =>
                            {
                                Some(e.url.clone())
                            }
                            _ => None,
                        };
                        let link = item
                            .link()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "#".to_string());
                        Some(Story {
                            title: esc(title),
                            link,
                            description: desc,
                            content,
                            image_url: img,
                            source_name: def.name.to_string(),
                            category: String::new(),
                            pub_date: item.pub_date().map(|d| d.trim().to_string()),
                            fetched_body: None,
                        })
                    })
                    .collect(),
                Err(e) => {
                    warn!("RSS parse ({}): {e}", def.name);
                    vec![]
                }
            },
            Err(e) => {
                warn!("Read ({}): {e}", def.name);
                vec![]
            }
        },
        Err(e) => {
            warn!("Fetch ({}): {e}", def.name);
            vec![]
        }
    }
}

async fn refresh(state: &AppState) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let defs = feed_defs();
    let mut all = Vec::new();
    for def in defs {
        let c = client.clone();
        if let Ok(Ok(stories)) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::spawn(async move { fetch_feed(&c, &def).await }),
        )
        .await
        {
            all.extend(stories);
        }
    }
    for s in &mut all {
        s.category = categorize(s);
    }
    let mut seen = HashSet::new();
    all.retain(|s| seen.insert(s.link.clone()));
    {
        let mut lock = state.stories.lock().unwrap();
        *lock = all;
    }
    info!("Loaded {} stories", state.stories.lock().unwrap().len());
}

fn relevance_score(s: &Story) -> i64 {
    let mut score = 0i64;

    // Freshness (strong signal)
    if let Some(d) = &s.pub_date {
        if let Ok(dt) = DateTime::parse_from_rfc2822(d) {
            let age_hours = Utc::now().signed_duration_since(dt.with_timezone(&Utc)).num_hours();
            if age_hours <= 0 {
                score += 420;
            } else if age_hours <= 6 {
                score += 360;
            } else if age_hours <= 24 {
                score += 280;
            } else if age_hours <= 48 {
                score += 180;
            } else if age_hours <= 96 {
                score += 90;
            }
        } else {
            score += 40;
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

fn render_index(stories: &[Story], cats: &[String], current: &str) -> Html<String> {
    let mut groups: HashMap<String, Vec<&Story>> = HashMap::new();
    for s in stories {
        groups.entry(s.category.clone()).or_default().push(s);
    }
    let mut sorted: Vec<_> = groups.into_values().collect();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()));

    let active_all = if current.is_empty() || current == "all" {
        "tab active"
    } else {
        "tab"
    };
    let mut tabs = format!(
        "<a class=\"{active}\" href=\"/\">All</a>",
        active = active_all
    );
    for c in cats {
        let a = if *c == current || (current == "all" && c == current) {
            "tab active"
        } else {
            "tab"
        };
        let cat_q = c.replace(' ', "%20");
        tabs.push_str(&format!(
            "<a class=\"{a}\" href=\"/?category={q}\">{n}</a>",
            a = a,
            q = cat_q,
            n = esc(c)
        ));
    }

    let mut ranked: Vec<&Story> = stories.iter().collect();
    ranked.sort_by(|a, b| {
        relevance_score(b)
            .cmp(&relevance_score(a))
            .then_with(|| b.pub_date.cmp(&a.pub_date))
    });

    let mut cards = String::new();
    for s in ranked {
        let (color, bg) = cat_color(&s.category);
        let img_placeholder = if let Some(ref url) = s.image_url {
            format!("<img class=\"ci\" src=\"{u}\" loading=\"lazy\">", u = esc(url))
        } else {
            format!("<img class=\"ci lazy-img\" data-link=\"{link}\">", link = esc(&s.link))
        };
        let desc = s
            .description
            .as_deref()
            .map(|d| d.chars().take(200).collect::<String>())
            .unwrap_or_default();
        let title = s.title.chars().take(140).collect::<String>();
        let date = s
            .pub_date
            .as_deref()
            .unwrap_or("Recently")
            .chars()
            .take(30)
            .collect::<String>();

        cards.push_str(&format!(
            "<a class=\"card\" href=\"/article/{slug}\">{img_placeholder}<div class=\"cb\"><span class=\"cs\">{src}</span><h2 class=\"ct\">{ttl}</h2><p class=\"cd\">{desc}</p><div class=\"cf\"><span class=\"tag\" style=\"background:{bg};color:{c};\">{cat}</span><span>{date}</span></div></div></a>",
            slug = s.slug(),
            img_placeholder = img_placeholder,
            src = esc(&s.source_name),
            ttl = esc(&title),
            desc = esc(&desc),
            bg = bg,
            c = color,
            cat = esc(&s.category),
            date = esc(&date)
        ));
    }

    let body_content = if cards.is_empty() {
        "<div class=\"empty\"><h3>No stories loaded yet</h3><p>Check back in a moment.</p></div>"
            .into()
    } else {
        format!("<div class=\"grid\">{}</div>", cards)
    };
    let css = make_css();
    let page_js = r#"document.addEventListener('DOMContentLoaded', function() {
    let lazyImages = document.querySelectorAll('.lazy-img');
    if (lazyImages.length === 0) return;

    let imageCache = new Map();

    async function loadImage(imgEl) {
        let link = imgEl.dataset.link;
        if (imageCache.has(link)) {
            imgEl.src = imageCache.get(link);
            return;
        }
        try {
            let resp = await fetch('/article/image?link=' + encodeURIComponent(link));
            if (!resp.ok) return;
            let data = await resp.json();
            if (data.url) {
                imgEl.src = data.url;
                imgEl.classList.add('loaded');
                imageCache.set(link, data.url);
            }
        } catch(e) {
            console.warn('Failed to load article image:', e);
        }
    }

    let observer = new IntersectionObserver((entries) => {
        entries.forEach(entry => {
            if (entry.isIntersecting) {
                loadImage(entry.target);
                observer.unobserve(entry.target);
            }
        });
    }, { rootMargin: '100px' });

    lazyImages.forEach(img => observer.observe(img));
});

function doRefresh(c){
    var isAll = (!c || c==='all' || c==='All');
    var u = isAll ? '/refresh' : ('/refresh?category=' + encodeURIComponent(c));
    window.location.assign(u);
}

function applyTheme(){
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
    Html(format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1.0\"><title>News</title><script src=\"https://unpkg.com/htmx.org@2.0.4\"></script><style>{}</style><script>{}</script></head><body><nav class=\"topbar\"><div class=\"ti\"><a href=\"/\" class=\"logo\">News<i>.</i></a><div style=\"display:flex;gap:8px;align-items:center;\"><button id=\"theme-btn\" class=\"ctrl-btn\" onclick=\"toggleTheme()\">☾ Dark</button><button onclick=\"doRefresh('{current}')\" class=\"ctrl-btn\">⟳ Refresh</button></div></div></nav><div class=\"tabs\"><div class=\"tbi\">{}</div></div><div class=\"main\">{}</div><footer>News Aggregator — Stories from around the web.</footer></body></html>",
        css,
        page_js,
        tabs,
        body_content,
        current = esc(current)
    ))
}

fn render_article(s: &Story) -> String {
    let (color, _) = cat_color(&s.category);
    let img = if let Some(ref url) = s.image_url {
        format!("<img class=\"ai\" src=\"{u}\" alt=\"\">", u = esc(url))
    } else {
        String::new()
    };

    let summary = s
        .content
        .clone()
        .or(s.description.clone())
        .unwrap_or("Loading full article...".to_string());
    let ttl = &s.title[..s.title.len().min(200)];
    let body_html = s
        .fetched_body
        .as_deref()
        .map(|h| h.to_string())
        .unwrap_or_else(|| format!("<p class=\"abody-p\">{}</p>", esc(&summary)));

    let auto_fetch = if s.fetched_body.is_none() {
        format!(
            " hx-get=\"/article/fetch/{slug}\" hx-trigger=\"load\" hx-swap=\"innerHTML\"",
            slug = s.slug()
        )
    } else {
        String::new()
    };

    let page_js = r#"function applyTheme(){var v=localStorage.getItem('darkMode');if(v==='true'||(v===null&&window.matchMedia('(prefers-color-scheme: dark)').matches)){document.documentElement.classList.add('dark-mode')}else{document.documentElement.classList.remove('dark-mode')}}
function toggleTheme(){var dark=document.documentElement.classList.toggle('dark-mode');localStorage.setItem('darkMode',dark?'true':'false');var b=document.getElementById('theme-btn');if(b){b.textContent=dark?'☀ Light':'☾ Dark';}}
applyTheme();window.addEventListener('load',function(){var b=document.getElementById('theme-btn');if(b){b.textContent=document.documentElement.classList.contains('dark-mode')?'☀ Light':'☾ Dark';}});"#;

    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"UTF-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1.0\"><title>{t}</title><style>{css}</style><script src=\"https://unpkg.com/htmx.org@2.0.4\"></script><script>{page_js}</script></head><body><nav class=\"topbar\"><div class=\"ti\"><div style=\"display:flex;gap:10px;align-items:center;\"><a href=\"/\" class=\"back\">&#8592;</a><a href=\"/\" class=\"logo\">News.</a></div><button id=\"theme-btn\" class=\"ctrl-btn\" onclick=\"toggleTheme()\">☾ Dark</button></div></nav><div class=\"art\"><span class=\"tag-lg\" style=\"background:{col}30;color:{c};\">{cat}</span><h1 class=\"atitle\">{ttl}</h1><div class=\"ameta\"><strong>{src}</strong> &#x2022; <time>{date}</time></div>{img}<div id=\"article-body\" class=\"abody\"{auto_fetch}>{body_html}</div><a href=\"{link}\" class=\"link\" target=\"_blank\" rel=\"noopener\">Open original &#8599;</a></div></body></html>",
        t = esc(&s.title),
        css = make_css(),
        col = color,
        c = color,
        cat = esc(&s.category),
        ttl = ttl,
        src = esc(&s.source_name),
        date = s.pub_date.as_deref().unwrap_or("Recently"),
        link = &s.link,
        auto_fetch = auto_fetch,
        body_html = body_html
    )
}

fn make_css() -> String {
    "body{font-family:-apple-system,BlinkMacSystemFont,'SF Pro Display','Segoe UI',sans-serif;background:#f5f5f7;color:#1d1d1f;line-height:1.5;-webkit-font-smoothing:antialiased;transition:background .2s,color .2s}*{margin:0;padding:0;box-sizing:border-box}.topbar{position:sticky;top:0;z-index:100;background:rgba(245,245,247,.85);backdrop-filter:blur(20px);border-bottom:1px solid #e5e5ea}.ti{max-width:1400px;margin:0 auto;padding:0 24px;height:56px;display:flex;align-items:center;justify-content:space-between}.logo{font-size:22px;font-weight:700;color:#1d1d1f;text-decoration:none;letter-spacing:-.5px}.logo i{color:#0071e3;font-style:normal}.ctrl-btn{background:#fff;border:1px solid #e5e5ea;border-radius:10px;padding:8px 12px;font-size:14px;cursor:pointer;color:#1d1d1f}.tabs{background:rgba(245,245,247,.85);backdrop-filter:blur(20px)}.tbi{max-width:1400px;margin:0 auto;padding:0 24px;display:flex;gap:4px;overflow-x:auto;scrollbar-width:none}.tbi::-webkit-scrollbar{display:none}.tab{padding:12px 18px;font-size:14px;font-weight:500;color:#6e6e73;background:none;border:none;white-space:nowrap;cursor:pointer;border-bottom:2px solid transparent;transition:all .2s}.tab:hover{color:#1d1d1f}.tab.active{color:#0071e3;border-bottom-color:#0071e3}.main{max-width:1400px;margin:0 auto;padding:24px}.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(300px,1fr));gap:20px;margin-bottom:32px}.card{background:#fff;border-radius:16px;overflow:hidden;box-shadow:0 2px 12px rgba(0,0,0,.08);transition:all .3s;text-decoration:none;color:inherit;display:flex;flex-direction:column}.card:hover{transform:translateY(-4px);box-shadow:0 8px 30px rgba(0,0,0,.12)}.ci{width:100%;height:190px;object-fit:cover;background:linear-gradient(135deg,#e8f0fe,#f5f5f7)}.ci.lazy-img{opacity:.6;transition:opacity .3s ease}.ci.lazy-img.loaded{opacity:1}.cb{padding:18px;flex:1;display:flex;flex-direction:column}.cs{font-size:12px;font-weight:600;text-transform:uppercase;letter-spacing:.5px;color:#0071e3;margin-bottom:8px}.ct{font-size:17px;font-weight:650;line-height:1.35;letter-spacing:-.2px;margin-bottom:10px;display:-webkit-box;-webkit-line-clamp:3;-webkit-box-orient:vertical;overflow:hidden}.cd{font-size:14px;color:#6e6e73;line-height:1.5;flex:1;display:-webkit-box;-webkit-line-clamp:3;-webkit-box-orient:vertical;overflow:hidden}.cf{padding-top:14px;margin-top:auto;font-size:12px;color:#6e6e73;display:flex;justify-content:space-between;align-items:center}.tag{padding:3px 10px;border-radius:20px;font-size:11px;font-weight:600}footer{max-width:1400px;margin:60px auto 0;padding:24px;text-align:center;font-size:13px;color:#8e8e93;border-top:1px solid #e5e5ea}.empty{text-align:center;padding:80px;color:#6e6e73}@media(max-width:768px){.grid{grid-template-columns:1fr}.main{padding:16px}.ci{height:160px}.ct{font-size:16px}}.art{max-width:800px;margin:0 auto;padding:40px 24px}.back{display:inline-flex;align-items:center;gap:6px;color:#0071e3;text-decoration:none;font-weight:500;padding-right:16px}.tag-lg{display:inline-block;padding:6px 16px;border-radius:20px;font-size:13px;font-weight:600;margin-bottom:16px}.atitle{font-size:36px;font-weight:750;line-height:1.2;letter-spacing:-.8px;margin-bottom:16px}.ameta{font-size:14px;color:#6e6e73;margin-bottom:32px;padding-bottom:24px;border-bottom:1px solid #e5e5ea}.ai{width:100%;border-radius:16px;margin-bottom:32px;max-height:400px;object-fit:cover}.abody{font-size:17px;line-height:1.75}.abody p{margin-bottom:20px}.link{display:inline-flex;align-items:center;gap:8px;background:#0071e3;color:#fff;padding:14px 28px;border-radius:12px;text-decoration:none;font-weight:600;margin-top:32px}.link:hover{opacity:.9}.abody-p{margin-bottom:20px;white-space:pre-wrap}html.dark-mode body{background:#111318;color:#e5e7eb}html.dark-mode .topbar,html.dark-mode .tabs{background:rgba(17,19,24,.88);border-color:#2a2f3a}html.dark-mode .logo{color:#f3f4f6}html.dark-mode .card{background:#1b1f27;box-shadow:0 2px 12px rgba(0,0,0,.45)}html.dark-mode .cd,html.dark-mode .cf,html.dark-mode .ameta,html.dark-mode footer,html.dark-mode .empty{color:#aab2c0}html.dark-mode .ctrl-btn{background:#1f2430;border-color:#394154;color:#eef2ff}html.dark-mode .tab{color:#9aa3b2}html.dark-mode .tab:hover{color:#eef2ff}html.dark-mode .ci{background:linear-gradient(135deg,#243042,#1a1f2b)}".into()
}

async fn index_handler(
    State(state): State<AppState>,
    Query(q): Query<PageQuery>,
) -> impl IntoResponse {
    let stories = state.stories.lock().unwrap();
    let all = &*stories;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for s in all {
        *counts.entry(s.category.clone()).or_default() += 1;
    }
    let mut cats: Vec<_> = counts.into_iter().map(|(n, _)| n).collect();
    cats.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));

    let filtered: Vec<Story> = match q.category.as_deref() {
        Some("all") | None => all.to_vec(),
        Some(cat) => all.iter().filter(|s| s.category == *cat).cloned().collect(),
    };
    render_index(&filtered, &cats, q.category.as_deref().unwrap_or(""))
}

async fn refresh_handler(
    State(state): State<AppState>,
    Query(q): Query<PageQuery>,
) -> impl IntoResponse {
    refresh(&state).await;

    let stories = state.stories.lock().unwrap();
    let all = &*stories;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for s in all {
        *counts.entry(s.category.clone()).or_default() += 1;
    }
    let mut cats: Vec<_> = counts.into_iter().map(|(n, _)| n).collect();
    cats.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));

    let filtered: Vec<Story> = match q.category.as_deref() {
        Some("all") | None => all.to_vec(),
        Some(cat) => all.iter().filter(|s| s.category == *cat).cloned().collect(),
    };

    render_index(&filtered, &cats, q.category.as_deref().unwrap_or(""))
}

async fn article_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let stories = state.stories.lock().unwrap();
    match stories.iter().find(|s| s.slug() == id) {
        Some(s) => Html(render_article(s)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Html("<h1>Not Found</h1><a href='/'>Back</a>".to_string()),
        )
            .into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ImageQuery {
    link: Option<String>,
}

#[axum::debug_handler]
async fn article_image_handler(
    State(state): State<AppState>,
    Query(q): Query<ImageQuery>,
) -> impl IntoResponse {
    let Some(link) = q.link else {
        return (
            StatusCode::BAD_REQUEST,
            axum::response::Json(serde_json::json!({"error": "missing link"})),
        )
            .into_response();
    };

    // Check cache first - release lock before async work
    let cached_img = {
        let stories = state.stories.lock().unwrap();
        stories
            .iter()
            .find(|s| s.link == link)
            .and_then(|s| s.image_url.clone())
    };

    if let Some(img) = cached_img {
        return axum::response::Json(serde_json::json!({"url": img})).into_response();
    }

    // Fetch article and extract image
    match extract_article_image(&link).await {
        Some(img_url) => {
            // Update cache with extracted image
            let mut stories = state.stories.lock().unwrap();
            if let Some(story) = stories.iter_mut().find(|s| s.link == link) {
                story.image_url = Some(img_url.clone());
            }
            axum::response::Json(serde_json::json!({"url": img_url})).into_response()
        }
        None => {
            warn!("No image found for: {}", link);
            (
                StatusCode::NOT_FOUND,
                axum::response::Json(serde_json::json!({"error": "no image"})),
            )
                .into_response()
        }
    }
}

async fn fetch_article_handler(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> impl IntoResponse {
    let (cached_body, link) = {
        let stories = state.stories.lock().unwrap();
        match stories.iter().find(|s| s.slug() == slug) {
            Some(s) => (s.fetched_body.clone(), Some(s.link.clone())),
            None => (None, None),
        }
    };

    if let Some(body) = cached_body {
        return Html(body);
    }

    let Some(link) = link else {
        warn!(
            "fetch_article_handler: Article not found for slug: {}",
            slug
        );
        return Html(
            "<p class=\"abody-p\" style=\"color:#ef4444;\">Article not found.</p>".to_string(),
        );
    };

    if link == "#" || link.is_empty() {
        warn!(
            "fetch_article_handler: No link available for slug: {}",
            slug
        );
        return Html(
            "<p class=\"abody-p\" style=\"color:#ef4444;\">No link available for this article.</p>"
                .to_string(),
        );
    }

    warn!("Fetching article: {}", link);
    let body = fetch_article_body(&link).await;

    {
        let mut stories = state.stories.lock().unwrap();
        if let Some(story) = stories.iter_mut().find(|s| s.slug() == slug) {
            story.fetched_body = Some(body.clone());
        }
    }

    Html(body)
}

async fn fallback_handler(State(state): State<AppState>, Path(path): Path<String>) -> Html<String> {
    match path.split_once('/') {
        Some(("article", slug)) => {
            let stories = state.stories.lock().unwrap();
            match stories.iter().find(|s| s.slug() == slug) {
                Some(s) => Html(render_article(s)),
                None => Html("<h1>Not Found</h1><a href=\"/\">Back to feed</a>".to_string()),
            }
        }
        _ => {
            let stories = state.stories.lock().unwrap();
            let all = &*stories;
            let mut counts: HashMap<String, usize> = HashMap::new();
            for s in all {
                *counts.entry(s.category.clone()).or_default() += 1;
            }
            let cats: Vec<String> = counts.into_iter().map(|(n, _)| n).collect();
            render_index(&all.to_vec(), &cats, "")
        }
    }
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
        stories: Arc::new(Mutex::new(Vec::new())),
    };

    tokio::spawn({
        let s = state.clone();
        async move {
            refresh(&s).await;
            loop {
                sleep(Duration::from_secs(900)).await;
                refresh(&s).await;
            }
        }
    });

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/refresh", get(refresh_handler))
        .route("/article/{id}", get(article_handler))
        .route("/article/fetch/{slug}", get(fetch_article_handler))
        .route("/article/image", get(article_image_handler))
        .fallback(fallback_handler)
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    info!("Server starting on http://0.0.0.0:3000 (press Ctrl+C to stop)");
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
