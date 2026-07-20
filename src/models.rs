use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct Story {
    pub title: String,
    pub link: String,
    pub description: Option<String>,
    pub content: Option<String>,
    pub image_url: Option<String>,
    pub source_name: String,
    pub category: String,
    pub published: Option<String>,
}

impl Story {
    pub fn link_hash(&self) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.link.hash(&mut hasher);
        format!("{:x}", hasher.finish())[..12].to_string()
    }
}

pub struct FeedConfig {
    pub url: &'static str,
    pub name: &'static str,
}

pub fn default_feeds() -> Vec<FeedConfig> {
    vec![
        FeedConfig {
            url: "https://rsshub.app/google/news/us",
            name: "Google News",
        },
        FeedConfig {
            url: "https://www.bbc.co.uk/news/rss.xml",
            name: "BBC News",
        },
        FeedConfig {
            url: "https://feeds.arstechnica.com/arstechnica/index",
            name: "Ars Technica",
        },
        FeedConfig {
            url: "https://www.theverge.com/rss/index.xml",
            name: "The Verge",
        },
        FeedConfig {
            url: "https://feeds.bbci.co.uk/news/world/rss.xml",
            name: "BBC World",
        },
        FeedConfig {
            url: "https://feeds.feedburner.com/TechCrunch/",
            name: "TechCrunch",
        },
    ]
}

/// Categorize a story. Categories are checked in order of specificity:
/// most specific first (Gaming, Health, Environment), broadest last (Technology).
pub fn categorize_story(story: &Story, source_name: &str) -> String {
    let title_lower = story.title.to_lowercase();
    let desc_lower = story
        .description
        .as_ref()
        .map(|d| d.to_lowercase())
        .unwrap_or_default();
    let content_lower = story
        .content
        .as_ref()
        .map(|c| c.to_lowercase())
        .unwrap_or_default();
    let text = format!("{} {} {}", title_lower, desc_lower, content_lower);

    // Gaming (most specific — low overlap)
    if contains_any(
        &text,
        &[
            "gaming",
            "gamer",
            "video game",
            "playstation",
            "xbox",
            "nintendo",
            "steam",
            "pc gaming",
            "esports",
            "retro game",
            "game review",
        ],
    ) {
        return "Gaming".to_string();
    }

    // Health (specific — doesn't overlap much with Science)
    if contains_any(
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
            "smoking",
        ],
    ) {
        return "Health".to_string();
    }

    // Environment (before Science)
    if contains_any(
        &text,
        &[
            "environment",
            "environmental",
            "climate change",
            "renewable energy",
            "carbon emission",
            "pollution",
            "conservation",
            "deforestation",
            "green energy",
            "sustainability",
            "wildlife",
            "extinction",
        ],
    ) {
        return "Environment".to_string();
    }

    // Politics (before Technology — policy articles about tech should be politics)
    if contains_any(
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
            "diplomatic",
            "ambassador",
            "sanction",
            "geopolitical",
            "war",
            "conflict",
            "military",
            "defense",
            "treaty",
        ],
    ) {
        return "Politics".to_string();
    }

    // World / International (before Business & Science)
    if contains_any(
        &text,
        &[
            "international",
            "global",
            "united nations",
            "un",
            "who",
            "nato",
            "eu union",
            "european union",
        ],
    ) {
        return "World".to_string();
    }

    // Business (before Technology)
    if contains_any(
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
            "blockchain",
            "trading",
            "investment fund",
            "banking sector",
            "business",
            "economy",
            "economic",
            "gdp",
            "unemployment",
        ],
    ) {
        return "Business".to_string();
    }

    // Science (before Technology — science articles may mention technology)
    if contains_any(
        &text,
        &[
            "science fiction",
            "scientific research",
            "discovery",
            "space mission",
            "nasa",
            "mars rover",
            "moon landing",
            "physics",
            "chemistry",
            "biology",
            "genetics",
            "evolution",
            "species",
            "fossil",
            "asteroid",
            "climate scientist",
            "research study",
        ],
    ) {
        return "Science".to_string();
    }

    // Entertainment (before Technology)
    if contains_any(
        &text,
        &[
            "movie review",
            "film festival",
            "oscar",
            "grammy",
            "television",
            "streaming series",
            "netflix show",
            "disney+",
            "concert tour",
            "album release",
            "celebrity",
            "hollywood",
            "award ceremony",
            "box office",
        ],
    ) {
        return "Entertainment".to_string();
    }

    // Sports (before Technology)
    if contains_any(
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
        return "Sports".to_string();
    }

    // Technology (MOST broad — check LAST)
    // Only catch genuinely tech-specific terms, not brand names or generic words
    if contains_any(
        &text,
        &[
            "artificial intelligence",
            "machine learning",
            "deep learning",
            "semiconductor",
            "cybersecurity",
            "data breach",
            "cloud computing",
            "blockchain technology",
            "quantum computing",
            "robotics",
            "autonomous vehicle",
            "software update",
            "processor chip",
            "app store",
            "smartphone review",
        ],
    ) {
        return "Technology".to_string();
    }

    // Fallback: still try source name for remaining broad matches
    if contains_any(
        &text,
        &[
            "software",
            "computer science",
            "code",
            "programming language",
            "developer",
            "startup funding",
            "silicon valley",
            "tech company",
        ],
    ) {
        return "Technology".to_string();
    }

    source_name.to_string()
}

fn contains_any(text: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| text.contains(kw))
}
