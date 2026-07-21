use crate::models::{FeedConfig, Story, categorize_story};
use anyhow::Result;
use rss::Channel;
use std::time::Duration;
use tracing::{info, warn};

// feed-rs for Atom/RSS resilience
use feed_rs::parser;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn fetch_all_feeds(feeds: &[FeedConfig], _category_filter: Option<&str>) -> Vec<Story> {
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36")
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(reqwest::header::ACCEPT, "application/rss+xml, application/atom+xml, application/xml, text/xml, */*".parse().unwrap());
            headers
        })
        .build()
        .unwrap_or_default();

    let mut tasks = Vec::new();

    for feed in feeds {
        let client = client.clone();
        let url = feed.url.to_string();
        let name = feed.name.to_string();

        tasks.push(tokio::spawn(async move {
            fetch_feed(&client, &url, &name).await
        }));
    }

    let mut stories = Vec::new();
    for task in tasks {
        if let Ok(result) = tokio::time::timeout(Duration::from_secs(12), task).await {
            if let Ok(mut feed_stories) = result {
                stories.append(&mut feed_stories);
            }
        }
    }

    // Categorize each story
    for story in &mut stories {
        story.category = categorize_story(story, &story.source_name);
    }

    // Deduplicate by link
    let mut seen = std::collections::HashSet::new();
    stories.retain(|s| seen.insert(s.link.clone()));

    info!("Fetched {} unique stories", stories.len());
    stories
}

async fn fetch_feed(client: &reqwest::Client, url: &str, source_name: &str) -> Result<Vec<Story>> {
    info!("Fetching feed: {}", source_name);

    // per-source fallback URLs (try primary first, then fallbacks)
    let fallbacks: Vec<&str> = match source_name {
        "CNN" => vec![url, "https://rsshub.app/cnn/topstories"],
        "The Verge" => vec![url, "https://rsshub.app/theverge"],
        "Reuters" => vec![url, "https://rsshub.app/reuters/topNews"],
        "Washington Post" => vec![url, "https://rsshub.app/washingtonpost/world"],
        "Google News" => vec![url, "https://news.google.com/rss?hl=en-US&gl=US&ceid=US:en"],
        _ => vec![url],
    };

    for try_url in fallbacks {
        // Add simple retry loop for transient network issues
        let mut attempts = 0u8;
        let mut body = String::new();
        loop {
            attempts += 1;
            match client.get(try_url).send().await {
                Ok(resp) => match resp.text().await {
                    Ok(t) => {
                        body = t;
                        break;
                    }
                    Err(e) => {
                        warn!("{}: error reading response body (attempt {}) from {}: {}", source_name, attempts, try_url, e);
                    }
                },
                Err(e) => {
                    warn!("{}: error sending request (attempt {}) to {}: {}", source_name, attempts, try_url, e);
                }
            }
            if attempts >= 3 {
                warn!("{}: giving up after {} attempts for {}", source_name, attempts, try_url);
                break;
            }
            // small backoff
            tokio::time::sleep(Duration::from_millis(300 * u64::from(attempts))).await;
        }

        if body.is_empty() {
            // try next fallback
            continue;
        }

        // Check if response contains XML-like content
        let lowered = body.to_lowercase();
        if !lowered.contains("<rss") && !lowered.contains("<?xml") && !lowered.contains("<feed") {
            warn!("{} @ {}: Response does not look like RSS/Atom (first 200 chars: {:?})", source_name, try_url, &body[..body.len().min(200)]);
            continue;
        }

        // First try rss::Channel (RSS)
        if let Ok(channel) = Channel::parse(&body) {
            let stories: Vec<Story> = channel
                .items()
                .iter()
                .take(15) // Limit to 15 items per feed
                .filter_map(|item| {
                    if item.title().is_empty() {
                        return None;
                    }

                    let description = item
                        .description()
                        .map(|d| strip_html(&d))
                        .or_else(|| item.content().map(|c| strip_html(&c)));

                    let content = item.content().map(|c| strip_html(&c));

                    // Try to extract image from multiple sources
                    let image_url = extract_image_from_item(item);

                    let published = item.pub_date().map(|d| format_published(d));

                    Some(Story {
                        title: sanitize_text(item.title()),
                        link: item.link().unwrap_or("#").to_string(),
                        description,
                        content,
                        image_url,
                        source_name: source_name.to_string(),
                        category: String::new(), // Filled in later by categorize_story
                        published,
                    })
                })
                .collect();

            return Ok(stories);
        }

        // If rss::Channel parsing didn't run (or wasn't used), try Atom/other formats via feed-rs
        match parser::parse(body.as_bytes()) {
            Ok(feed) => {
                let stories: Vec<Story> = feed
                    .entries
                    .iter()
                    .take(15)
                    .filter_map(|entry| {
                        let title = entry
                            .title
                            .as_ref()
                            .map(|t| t.content.clone())
                            .unwrap_or_default();
                        if title.trim().is_empty() {
                            return None;
                        }

                        let link = entry
                            .links
                            .iter()
                            .find(|l| l.rel.as_deref().unwrap_or("") == "alternate")
                            .or_else(|| entry.links.first())
                            .map(|l| l.href.clone())
                            .unwrap_or_else(|| "#".to_string());

                        let description = entry
                            .summary
                            .as_ref()
                            .map(|s| strip_html(&s.content))
                            .or_else(|| entry.content.first().and_then(|c| c.body.clone()).map(|b| strip_html(&b)));

                        let content = entry
                            .content
                            .first()
                            .and_then(|c| c.body.clone())
                            .map(|b| strip_html(&b));

                        let published = entry.published.map(|dt| dt.to_rfc2822());

                        Some(Story {
                            title: sanitize_text(&title),
                            link,
                            description,
                            content,
                            image_url: None,
                            source_name: source_name.to_string(),
                            category: String::new(),
                            published,
                        })
                    })
                    .collect();

                return Ok(stories);
            }
            Err(e) => {
                warn!("feed-rs parse ({} @ {}): {}", source_name, try_url, e);
                continue;
            }
        }
    }

    Ok(vec![])
}

fn strip_html(html: &str) -> String {
    let mut result = String::new();
    let mut in_tag = false;
    let last_char_is_space = || result.ends_with(' ');

    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                continue;
            }
            '>' => {
                in_tag = false;
                result.push(' ');
                continue;
            }
            _ if !in_tag => {
                if ch.is_whitespace() {
                    if last_char_is_space() {
                        continue;
                    }
                    result.push(' ');
                } else {
                    result.push(ch);
                }
            }
            _ => continue,
        }
    }

    result.trim().to_string()
}

fn sanitize_text(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f'))
        .collect()
}

fn format_published(date_str: &str) -> String {
    // Parse and show relative time - simplified version
    date_str.to_string()
}

/// Extract image URL from an RSS item using multiple strategies.
pub fn extract_image_from_item(item: &rss::Item) -> Option<String> {
    // 1. Try enclosure (image MIME type with valid length)
    for enc in item.enclosures() {
        if enc
            .mime_type
            .as_ref()
            .map_or(false, |m| m.starts_with("image/"))
            && enc.length.unwrap_or(0) > 1000
        {
            return Some(enc.url.clone());
        }
    }

    // 2. Try media:content / media:thumbnail attributes
    for attr in item.attributes() {
        let name = &attr.0;
        if name.starts_with("media:") || name.starts_with("xmlns:media") {
            let url = &attr.1;
            if is_valid_image_url(url) {
                return Some(url.clone());
            }
        }
    }

    // 3. Try description or content HTML for img tags
    for field in [item.description(), item.content()] {
        if let Some(html) = field {
            if let Some(img_url) = extract_img_from_html(&html) {
                return Some(img_url);
            }
        }
    }

    // 4. Try media:thumbnail with width=300 (larger image)
    for attr in item.attributes() {
        let name = &attr.0;
        if name.starts_with("media:") {
            if is_valid_image_url(&attr.1) {
                return Some(attr.1.clone());
            }
        }
    }

    None
}

fn extract_img_from_html(html: &str) -> Option<String> {
    let lower = html.to_lowercase();
    if let Some(start) = lower.find("<img") {
        let remaining = &html[start..];
        if let Some(src_start) = remaining.to_lowercase().find("src=\"") {
            let offset = start + src_start + 6;
            let url_remaining = &html[offset..];
            if let Some(end) = url_remaining.find('"') {
                let url = &url_remaining[..end];
                if url.starts_with("http") && is_valid_image_url(url) {
                    return Some(url.to_string());
                }
            }
        }
    }
    None
}

fn is_valid_image_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    if lower.contains("/icon") || lower.contains("/favicon") {
        return false;
    }
    [".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}
