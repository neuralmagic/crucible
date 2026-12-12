use std::collections::BTreeSet;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TagsError {
    #[error("{0} tags exceeds the limit of 20")]
    TooMany(usize),
    #[error(
        "tag {0:?} must be 1–40 ASCII letters or digits, starting with a letter or digit; hyphens, underscores and slashes are allowed after the first character"
    )]
    Invalid(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Tags(Vec<String>);

impl Tags {
    pub fn parse(values: Vec<String>) -> Result<Self, TagsError> {
        if values.len() > 20 {
            return Err(TagsError::TooMany(values.len()));
        }
        let mut tags = BTreeSet::new();
        for value in values {
            let tag = value.trim().to_ascii_lowercase();
            if tag.len() > 40
                || !tag.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !tag
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_/".contains(&c))
            {
                return Err(TagsError::Invalid(value));
            }
            tags.insert(tag);
        }
        Ok(Self(tags.into_iter().collect()))
    }

    pub fn values(&self) -> &[String] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use crate::playbooks::tags::{Tags, TagsError};

    #[test]
    fn tags_are_normalized_sorted_and_deduplicated() {
        let tags = Tags::parse(vec![" GPU ".into(), "team/platform".into(), "gpu".into()]).unwrap();
        assert_eq!(tags.values(), ["gpu", "team/platform"]);
        assert!(Tags::parse(Vec::new()).unwrap().values().is_empty());
    }

    #[test]
    fn invalid_tags_and_unbounded_lists_are_refused() {
        for tag in ["", "two words", "-prefix", "café", "a,b"] {
            assert!(matches!(
                Tags::parse(vec![tag.into()]),
                Err(TagsError::Invalid(_))
            ));
        }
        assert!(Tags::parse(vec!["a".repeat(41)]).is_err());
        assert!(matches!(
            Tags::parse(vec!["gpu".into(); 21]),
            Err(TagsError::TooMany(21))
        ));
    }
}
