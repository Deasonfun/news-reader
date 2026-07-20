use crate::models::{FeedConfig, Story, categorize_story};
use anyhow::Result;
use rss::Channel;
use std::time::Duration;
use tracing::info;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn fetch_all_feeds(feeds: &[FeedConfig], _category_filter: Option<&str>) -> Vec<Story> {
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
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

    let resp = client.get(url).send().await?;
    let body = resp.text().await?;

    // Check if response is actually XML before parsing
    let trimmed = body.trim();
    if !trimmed.starts_with("<rss") && !trimmed.starts_with("<?xml") {
        warn!(
            "{}: Response does not look like RSS (first 100 chars: {:?})",
            source_name,
            &body[..body.len().min(100)]
        );
        return Ok(vec![]);
    }

    let channel = match Channel::parse(&body) {
        Ok(ch) => ch,
        Err(e) => {
            warn!("RSS parse ({}): {e}", source_name);
            return Ok(vec![]);
        }
    };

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

    Ok(stories)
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
