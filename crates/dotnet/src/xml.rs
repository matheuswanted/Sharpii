use anyhow::{Context as _, Result, bail};
use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};

pub(crate) fn attribute_map(start: &BytesStart<'_>) -> Result<Vec<(String, String)>> {
    let mut attributes = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute.context("malformed attribute")?;
        let name = String::from_utf8_lossy(attribute.key.local_name().as_ref()).into_owned();
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .with_context(|| format!("malformed value of attribute {name}"))?
            .into_owned();
        attributes.push((name, value));
    }
    Ok(attributes)
}

pub(crate) fn attribute<'a>(attributes: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(attribute_name, _)| attribute_name == name)
        .map(|(_, value)| value.as_str())
}

pub(crate) fn local_name(start: &BytesStart<'_>) -> String {
    String::from_utf8_lossy(start.local_name().as_ref()).into_owned()
}

/// quick-xml delivers entities and CDATA as separate events, so a reader that only looks at
/// `Event::Text` silently drops `<`, `>` and `&` from element text.
pub(crate) fn push_text_event(buffer: &mut String, event: &Event<'_>) -> Result<bool> {
    match event {
        Event::Text(text) => {
            buffer.push_str(
                &text
                    .xml_content(XmlVersion::Implicit1_0)
                    .context("malformed text")?,
            );
        }
        Event::CData(data) => {
            buffer.push_str(&data.decode().context("malformed CDATA section")?);
        }
        Event::GeneralRef(reference) => {
            if let Some(character) = reference
                .resolve_char_ref()
                .context("malformed character reference")?
            {
                buffer.push(character);
            } else {
                let name = reference.decode().context("malformed entity reference")?;
                match name.as_ref() {
                    "lt" => buffer.push('<'),
                    "gt" => buffer.push('>'),
                    "amp" => buffer.push('&'),
                    "quot" => buffer.push('"'),
                    "apos" => buffer.push('\''),
                    other => bail!("unknown entity &{other};"),
                }
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(crate) fn normalize_path(path: &str) -> String {
    let mut normalized = path.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_string();
    }
    normalized
}

pub(crate) fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use quick_xml::Reader;

    fn element_text(xml: &str) -> Result<String> {
        let mut reader = Reader::from_str(xml);
        let mut text = String::new();
        loop {
            let event = reader.read_event()?;
            if matches!(event, Event::Eof) {
                return Ok(text);
            }
            push_text_event(&mut text, &event)?;
        }
    }

    #[test]
    fn push_text_event_resolves_entities_cdata_and_character_references() {
        // synthetic
        assert_eq!(
            element_text("<a>x &lt;y&gt; &amp; &#10;z<![CDATA[<raw>]]></a>").unwrap(),
            "x <y> & \nz<raw>"
        );
        assert_eq!(element_text("<a>&quot;&apos;&#x41;</a>").unwrap(), "\"'A");
        assert!(element_text("<a>&bogus;</a>").is_err());
    }

    #[test]
    fn normalize_path_converts_separators_and_strips_dot_slash() {
        // synthetic
        assert_eq!(normalize_path("a\\b"), "a/b");
        assert_eq!(normalize_path(".\\a"), "a");
        assert_eq!(normalize_path("..\\a\\b.cs"), "../a/b.cs");
        assert_eq!(normalize_path("/abs"), "/abs");
        assert_eq!(normalize_path(""), "");
    }

    #[test]
    fn attribute_map_uses_local_names_and_normalized_values() {
        // synthetic
        let mut reader = Reader::from_str("<a x:Name=\"1&amp;2\" Path=\"p\tq\"/>");
        let Event::Empty(start) = reader.read_event().unwrap() else {
            panic!("expected an empty element");
        };
        let attributes = attribute_map(&start).unwrap();
        assert_eq!(attribute(&attributes, "Name"), Some("1&2"));
        assert_eq!(attribute(&attributes, "Path"), Some("p q"));
        assert_eq!(attribute(&attributes, "Missing"), None);
        assert_eq!(local_name(&start), "a");
    }
}
