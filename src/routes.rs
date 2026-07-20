use askama::Template;
use axum::{Json, extract::Query, response::IntoResponse};
use std::collections::HashMap;
use std::sync::Mutex;

use crate::fetcher::fetch_all_feeds;
use crate::models::{FeedConfig, Story, categorize_story, default_feeds, md5};

#[derive(serde::Serialize)]
pub struct IndexTemplate {
    pub stories: Vec<Story>,
    pub categories: Vec<String>,
    pub current_category: String,
}

impl Template {
    fn render_index(&self) -> String {
        format!("Index") // placeholder
    }
}

// State shared across requests
pub struct AppState {
    pub stories: Mutex<Vec<Story>>,
}

#[derive(serde::Deserialize, Default)]
pub struct CategoryQuery {
    pub category: Option<String>,
}

#[axum::debug_handler]
pub async fn index_handler(Query(params): Query<CategoryQuery>) -> impl IntoResponse {
    let state = app_state().clone();
    let stories = state.stories.lock().unwrap();

    // Get unique categories from stories
    let mut categories: Vec<String> = stories
        .iter()
        .map(|s| s.category.clone())
        .filter(|c| !c.is_empty())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    categories.sort();

    // Filter stories by category if specified
    let filtered_stories = params
        .category
        .as_ref()
        .map(|cat| {
            if cat == "all" || cat.is_empty() {
                stories.clone()
            } else {
                stories
                    .iter()
                    .filter(|s| s.category == *cat)
                    .cloned()
                    .collect()
            }
        })
        .unwrap_or_else(|| stories.clone());

    // Re-categorize with a cleaner group-by
    let grouped = group_by_category(filtered_stories);

    IndexTemplate {
        stories: grouped,
        categories,
        current_category: params.category.unwrap_or_default(),
    }
}

fn group_by_category(stories: Vec<Story>) -> Vec<(String, Vec<Story>)> {
    let mut groups: HashMap<String, Vec<Story>> = HashMap::new();
    for story in stories {
        groups
            .entry(story.category.clone())
            .or_default()
            .push(story);
    }
    let mut result: Vec<_> = groups.into_iter().collect();
    result.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    result
}

pub async fn article_handler(link_hash: String) -> impl IntoResponse {
    let state = app_state().clone();
    let stories = state.stories.lock().unwrap();

    // Find the story by hash of its link
    let story = stories.iter().find(|s| s.link_hash() == link_hash).cloned();

    match story {
        Some(s) => TemplateResponse {
            title: &s.title,
            story: Some(s),
        },
        None => TemplateResponse {
            title: "Article Not Found",
            story: None,
        },
    }
}

// Simple template wrapper
#[derive(serde::Serialize)]
pub struct TemplateResponse {
    pub title: &'static str,
    pub story: Option<Story>,
}

impl IntoResponse for TemplateResponse {
    fn into_response(self) -> axum::response::Response {
        if let Some(story) = self.story {
            // Render article page inline
            let html = format!(
                r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>{}</title>
    <script src="https://unpkg.com/htmx.org@2.0.4"></script>
    <style>
        * {{ margin: 0; padding: 0; box-sizing: border-box; }}
        body {{ font-family: -apple-system, BlinkMacSystemFont, 'SF Pro Display', sans-serif; background: #f5f5f7; color: #1d1d1f; line-height: 1.6; }}
        .top-bar {{ position: sticky; top: 0; z-index: 100; background: rgba(245,245,247,0.8); backdrop-filter: blur(20px); border-bottom: 1px solid #e5e5ea; }}
        .top-bar-inner {{ max-width: 1400px; margin: 0 auto; padding: 0 24px; height: 56px; display: flex; align-items: center; justify-content: space-between; }}
        .logo {{ font-size: 22px; font-weight: 700; color: #1d1d1f; text-decoration: none; letter-spacing: -0.5px; }}
        .logo span {{ color: #0071e3; }}
        .container {{ max-width: 800px; margin: 0 auto; padding: 40px 24px; }}
        .article-category {{ display: inline-block; background: rgba(0,113,227,0.1); color: #0071e3; padding: 6px 16px; border-radius: 20px; font-size: 13px; font-weight: 600; margin-bottom: 16px; }}
        .article-title {{ font-size: 36px; font-weight: 750; line-height: 1.2; letter-spacing: -0.8px; margin-bottom: 16px; }}
        .article-meta {{ font-size: 14px; color: #6e6e73; margin-bottom: 32px; padding-bottom: 24px; border-bottom: 1px solid #e5e5ea; }}
        .article-image {{ width: 100%; border-radius: 16px; margin-bottom: 32px; }}
        .article-body {{ font-size: 17px; line-height: 1.75; }}
        .article-body p {{ margin-bottom: 20px; }}
        .source-link {{ display: inline-flex; align-items: center; gap: 8px; background: #0071e3; color: white; padding: 14px 28px; border-radius: 12px; text-decoration: none; font-weight: 600; margin-top: 32px; transition: all 0.2s; }}
        .source-link:hover {{ opacity: 0.9; }}
        .back-link {{ display: inline-flex; align-items: center; gap: 6px; color: #0071e3; text-decoration: none; font-weight: 500; margin-bottom: 32px; }}
        .back-link:hover {{ text-decoration: underline; }}
    </style>
</head>
<body>
    <nav class="top-bar">
        <div class="top-bar-inner">
            <a href="/" class="logo" hx-get="/" hx-target="body">News<span>.</span></a>
        </div>
    </nav>
    <div class="container">
        <a href="/" class="back-link" hx-get="/" hx-target="body" hx-push-url="true">&#8592; Back to feed</a>
        <span class="article-category">{}</span>
        <h1 class="article-title">{}</h1>
        <div class="article-meta">
            <strong>{}</strong> &middot; {}
        </div>
        {image}
        <div class="article-body">{}</div>
        <a href="{}" class="source-link" target="_blank" rel="noopener">Read on {} &#8599;</a>
    </div>
</body>
</html>"#,
                story.title,
                escape(&story.category),
                escape(&story.title),
                escape(&story.source_name),
                escape(story.published.as_deref().unwrap_or("Recently")),
                if let Some(img) = &story.image_url {
                    format!(
                        "<img class=\"article-image\" src=\"{}\" alt=\"\">",
                        escape(img)
                    )
                } else {
                    String::new()
                },
                story
                    .content
                    .as_ref()
                    .map(|c| strip_html(c).replace('\n', "<br>"))
                    .unwrap_or(
                        story
                            .description
                            .clone()
                            .unwrap_or("No content available.".to_string())
                    ),
                story.link,
                &story.source_name,
            );
            html.into_response()
        } else {
            format!(r#"<!DOCTYPE html><html><head><title>Not Found</title></head><body style="font-family:system-ui;text-align:center;padding:100px;"><h1>Article not found</h1><br><a href="/" hx-get="/" hx-target="body">Back to feed</a></body></html>"#).into_response()
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

static mut APP_STATE: Option<std::sync::Arc<AppState>> = None;

pub fn init_app_state(stories: Vec<Story>) {
    unsafe {
        APP_STATE = Some(std::sync::Arc::new(AppState {
            stories: Mutex::new(stories),
        }));
    }
}

pub fn app_state() -> std::sync::Arc<AppState> {
    unsafe { APP_STATE.clone().expect("AppState not initialized") }
}
