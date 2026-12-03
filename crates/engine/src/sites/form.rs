use url::Url;

pub const MAX_FORM_POSTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageAction {
    Follow {
        url: Url,
        wait: std::time::Duration,
    },
    Post {
        url: Url,
        fields: Vec<(String, String)>,
    },
}

impl PageAction {
    pub(super) fn follow(url: Url) -> Self {
        Self::Follow {
            url,
            wait: std::time::Duration::ZERO,
        }
    }
}

pub fn waiting_page(base: &Url, html: &str) -> Option<PageAction> {
    let tags = tags(html);
    for tag in &tags {
        if tag.name == "meta" && tag.get("http-equiv").eq_ignore_ascii_case("refresh") {
            if let Some(action) = refresh(base, tag.get("content")) {
                return Some(action);
            }
        }
    }
    for (index, tag) in tags.iter().enumerate() {
        if tag.name != "form" || !tag.get("method").eq_ignore_ascii_case("post") {
            continue;
        }
        let Some(url) = link(base, tag.get("action")).filter(|url| url.origin() == base.origin())
        else {
            continue;
        };
        let controls = &tags[index + 1..];
        let Some(end) = controls
            .iter()
            .position(|tag| matches!(tag.name.as_str(), "form" | "/form"))
        else {
            continue;
        };
        if controls[end].name != "/form" {
            continue;
        }
        let controls = &controls[..end];
        // Submit confirmation forms whose fields are already populated by the server.
        if controls.iter().any(|tag| {
            matches!(tag.name.as_str(), "textarea" | "select" | "iframe")
                || tag.name == "input"
                    && !matches!(
                        tag.get("type").to_ascii_lowercase().as_str(),
                        "hidden" | "submit" | "button"
                    )
        }) {
            continue;
        }
        let mut fields = hidden_fields(controls);
        let confirmation = [tag.get("id"), tag.get("name"), url.path()]
            .into_iter()
            .chain(fields.iter().map(|(name, _)| name.as_str()))
            .chain(
                controls
                    .iter()
                    .filter(|tag| matches!(tag.name.as_str(), "button" | "input"))
                    .flat_map(|tag| [tag.get("name"), tag.get("value"), tag.text.as_str()]),
            )
            .any(|value| {
                let value = value.to_ascii_lowercase();
                ["confirm", "download", "continue", "wait"]
                    .iter()
                    .any(|word| value.contains(word))
            });
        if !confirmation {
            continue;
        }
        if let Some(submit) = controls.iter().find(|tag| {
            (tag.name == "button" && matches!(tag.get("type"), "" | "submit")
                || tag.name == "input" && tag.get("type").eq_ignore_ascii_case("submit"))
                && !tag.has("disabled")
                && !tag.get("name").is_empty()
        }) {
            fields.push((submit.get("name").into(), submit.get("value").into()));
        }
        return Some(PageAction::Post { url, fields });
    }
    None
}

fn refresh(base: &Url, content: &str) -> Option<PageAction> {
    let (delay, location) = content.split_once(';')?;
    let (key, target) = location.trim().split_once('=')?;
    let seconds: f64 = delay.trim().parse().ok()?;
    let target = target.trim().trim_matches(['\'', '"']);
    if !key.trim().eq_ignore_ascii_case("url")
        || target.is_empty()
        || !(0.0..=30.0).contains(&seconds)
    {
        return None;
    }
    Some(PageAction::Follow {
        url: link(base, target)?,
        wait: std::time::Duration::from_secs_f64(seconds),
    })
}

pub(super) fn link(base: &Url, value: &str) -> Option<Url> {
    let mut url = base.join(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || base.scheme() == "https" && url.scheme() == "http"
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

pub(super) fn hidden_fields(tags: &[Tag]) -> Vec<(String, String)> {
    tags.iter()
        .filter(|tag| {
            tag.name == "input"
                && tag.get("type").eq_ignore_ascii_case("hidden")
                && !tag.has("disabled")
                && !tag.get("name").is_empty()
        })
        .map(|tag| (tag.get("name").into(), tag.get("value").into()))
        .collect()
}

pub(crate) struct Tag {
    pub(crate) name: String,
    attrs: Vec<(String, String)>,
    pub(crate) text: String,
}

impl Tag {
    pub(crate) fn get(&self, key: &str) -> &str {
        self.attrs
            .iter()
            .find(|(name, _)| name == key)
            .map_or("", |(_, value)| value)
    }

    fn has(&self, key: &str) -> bool {
        self.attrs.iter().any(|(name, _)| name == key)
    }
}

pub(crate) fn tags(html: &str) -> Vec<Tag> {
    let lowercase = html.to_ascii_lowercase();
    let mut rest = html;
    let mut output = Vec::new();
    while let Some((_, tail)) = rest.split_once('<') {
        if let Some(comment) = tail.strip_prefix("!--") {
            let Some((_, next)) = comment.split_once("-->") else {
                break;
            };
            rest = next;
            continue;
        }
        let mut quote = None;
        let end = tail
            .char_indices()
            .find_map(|(index, ch)| match (quote, ch) {
                (None, '>' | '<') => Some(index),
                (None, '\'' | '"') => {
                    quote = Some(ch);
                    None
                }
                (Some(open), ch) if open == ch => {
                    quote = None;
                    None
                }
                _ => None,
            });
        let Some(end) = end else { break };
        let raw = &tail[..end];
        rest = &tail[end..];
        if !rest.starts_with('>') {
            continue;
        }
        rest = &rest[1..];
        let name_end = raw
            .find(|ch: char| ch.is_ascii_whitespace())
            .unwrap_or(raw.len());
        let name = raw[..name_end].trim_end_matches('/').to_ascii_lowercase();
        if matches!(name.as_str(), "script" | "style" | "textarea" | "template") {
            let close = format!("</{name}");
            let Some(end) = lowercase[html.len() - rest.len()..].find(&close) else {
                break;
            };
            rest = &rest[end..];
        }
        if name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '/') {
            let text = entities(rest.split('<').next().unwrap_or_default().trim());
            output.push(Tag {
                name,
                attrs: attributes(&raw[name_end..]),
                text,
            });
        }
    }
    output
}

fn attributes(mut raw: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    while !raw.trim_start().is_empty() {
        raw = raw.trim_start();
        let key_end = raw
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '=' || ch == '/')
            .unwrap_or(raw.len());
        if key_end == 0 {
            raw = &raw[1..];
            continue;
        }
        let key = raw[..key_end].to_ascii_lowercase();
        raw = raw[key_end..].trim_start();
        let mut value = "";
        if let Some(after) = raw.strip_prefix('=') {
            raw = after.trim_start();
            if let Some(quote) = raw.chars().next().filter(|ch| matches!(ch, '\'' | '"')) {
                if let Some((field, tail)) = raw[1..].split_once(quote) {
                    value = field;
                    raw = tail;
                } else {
                    break;
                }
            } else {
                let end = raw
                    .find(|ch: char| ch.is_ascii_whitespace())
                    .unwrap_or(raw.len());
                value = &raw[..end];
                raw = &raw[end..];
            }
        }
        attrs.push((key, entities(value)));
    }
    attrs
}

fn entities(mut raw: &str) -> String {
    let mut decoded = String::new();
    while let Some((plain, entity)) = raw.split_once('&') {
        decoded.push_str(plain);
        let named = entity[..entity.floor_char_boundary(16)].split_once(';');
        let value = named.and_then(|(name, tail)| {
            let value = match name {
                "amp" => '&',
                "quot" => '"',
                "apos" => '\'',
                "lt" => '<',
                "gt" => '>',
                "nbsp" => ' ',
                _ => {
                    let code = name.strip_prefix('#')?;
                    let number = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => code.parse().ok()?,
                    };
                    char::from_u32(number)?
                }
            };
            Some((value, tail))
        });
        if let Some((value, tail)) = value {
            decoded.push(value);
            raw = tail;
        } else {
            decoded.push('&');
            raw = entity;
        }
    }
    decoded.push_str(raw);
    decoded
}
