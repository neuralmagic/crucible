use std::sync::Arc;

use anyhow::Context;
use base64::Engine;
use rune::{Image, ImageCache, Latest, Tx, Waker};

use crate::App;
use crate::captured::Kind;

#[derive(Clone)]
pub(crate) struct Document {
    pub name: String,
    pub origin: String,
    pub bytes: Arc<[u8]>,
    pub kind: Kind,
    pub image: Option<Image>,
    pub is_image: bool,
    image_pending: bool,
}

impl Document {
    pub fn text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.bytes)
    }

    pub fn filename(&self) -> &str {
        self.name
            .rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or("artifact")
    }

    pub fn label(&self) -> &'static str {
        if self.is_image {
            return "Image";
        }
        match self.kind {
            Kind::Html => "HTML",
            Kind::Markdown => "Markdown",
            Kind::Patch => "Diff",
            Kind::Json | Kind::JsonLines => "JSON",
            Kind::Text => "File",
        }
    }
}

#[derive(Default)]
pub(crate) struct Viewer {
    pub run: Option<Document>,
    pub expanded: Option<Document>,
    pub actual_size: bool,
    pub diff: rune_kit::diff::DiffState,
    pub saved: Option<Result<String, String>>,
    images: Option<ImageCache>,
    saver: Option<Latest<Result<String, String>>>,
}

impl Viewer {
    pub fn expand(&mut self, document: Document) {
        self.diff.set_files(if document.kind == Kind::Patch {
            document
                .text()
                .map(rune_kit::diff::parse)
                .unwrap_or_default()
        } else {
            Vec::new()
        });
        self.expanded = Some(document);
        self.actual_size = false;
        self.saved = None;
    }

    pub fn clear(&mut self) {
        self.run = None;
        self.expanded = None;
        self.diff.set_files(Vec::new());
        self.saved = None;
        if let Some(saver) = &self.saver {
            saver.cancel();
        }
    }

    pub fn setup(&mut self, waker: Waker) {
        self.images = Some(ImageCache::new(waker.clone()));
        self.saver = Some(Latest::new(waker));
    }

    pub fn document(
        &self,
        name: &str,
        origin: &str,
        bytes: &[u8],
        media: Option<&str>,
    ) -> Document {
        let extension = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let is_image = match media {
            Some(media) => matches!(
                media.split(';').next().unwrap_or("").trim(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ),
            None => matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"),
        };
        let bytes: Arc<[u8]> = bytes.into();
        let image = is_image
            .then(|| {
                self.images
                    .as_ref()
                    .map(|cache| cache.load(Arc::clone(&bytes)))
            })
            .flatten();
        let kind = match media.map(|m| m.split(';').next().unwrap_or("").trim()) {
            Some("text/html") => Kind::Html,
            Some("text/markdown") => Kind::Markdown,
            Some("application/json") => Kind::Json,
            _ => Kind::of(name),
        };
        Document {
            name: name.into(),
            origin: origin.into(),
            bytes,
            kind,
            image_pending: image.is_some(),
            image,
            is_image,
        }
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for document in [&mut self.run, &mut self.expanded].into_iter().flatten() {
            if document.image_pending
                && document
                    .image
                    .as_ref()
                    .is_some_and(|image| image.is_ready() || image.error().is_some())
            {
                document.image_pending = false;
                changed = true;
            }
        }
        if let Some(result) = self.saver.as_ref().and_then(Latest::take) {
            self.saved = Some(result);
            changed = true;
        }
        changed
    }

    pub fn saving(&self) -> bool {
        self.saver.as_ref().is_some_and(Latest::is_pending)
    }
}

impl App {
    pub(crate) fn open_evidence(
        &mut self,
        decision: &str,
        task: &str,
        file: &crux::dto::DecisionFile,
    ) {
        match evidence_bytes(file) {
            Ok(bytes) => {
                let document = self.artifacts.document(
                    &file.path,
                    &format!("Decision {decision} · {task}"),
                    &bytes,
                    Some(&file.media_type),
                );
                self.artifacts.expand(document);
                self.files_html_source = false;
                self.files_md_source = false;
            }
            Err(error) => self.artifacts.saved = Some(Err(error.to_string())),
        }
    }

    #[cfg(all(target_os = "macos", not(feature = "hot")))]
    pub(crate) fn artifact_html(&self) -> Option<&str> {
        if self.files_html_source {
            return None;
        }
        let document = match &self.artifacts.expanded {
            Some(document) => document,
            None => {
                let opened = self.remote.opened_file.as_ref()?;
                let (run, key, _) = self.wanted_file()?;
                if opened.run != run || opened.key != key {
                    return None;
                }
                self.artifacts.run.as_ref()?
            }
        };
        (document.kind == Kind::Html && !document.is_image)
            .then(|| document.text().ok())
            .flatten()
    }

    pub(crate) fn save_artifact(&mut self, document: Document, tx: &mut Tx) {
        self.artifacts.saved = None;
        tx.save_file(
            rune::FileDialogOptions {
                title: "Save artifact".into(),
                file_name: Some(document.filename().to_string()),
                ..Default::default()
            },
            move |app: &mut App, result, _| match result {
                Ok(Some(path)) => {
                    if let Some(saver) = &app.artifacts.saver {
                        saver.request((document.bytes, path), |(bytes, path)| {
                            save_original(&path, &bytes)
                                .map(|()| format!("Saved {}", path.display()))
                                .map_err(|error| format!("{error:#}"))
                        });
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    app.artifacts.saved =
                        Some(Err(format!("Could not choose a destination: {error}")))
                }
            },
        );
    }
}

const EVIDENCE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
enum EvidenceError {
    #[error("attachment {name:?} exceeds the 8 MiB preview limit")]
    TooLarge { name: String },
    #[error("attachment {name:?} could not be decoded: {source}")]
    Decode {
        name: String,
        source: base64::DecodeError,
    },
}

fn evidence_bytes(file: &crux::dto::DecisionFile) -> Result<Vec<u8>, EvidenceError> {
    let too_large = || EvidenceError::TooLarge {
        name: file.path.clone(),
    };
    if file.base64.len() > EVIDENCE_BYTES.div_ceil(3) * 4 {
        return Err(too_large());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&file.base64)
        .map_err(|source| EvidenceError::Decode {
            name: file.path.clone(),
            source,
        })?;
    if bytes.len() > EVIDENCE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

fn save_original(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::write(path, bytes).with_context(|| format!("save artifact to {}", path.display()))
}

#[cfg(test)]
mod tests {
    use crate::artifacts::{EVIDENCE_BYTES, EvidenceError, Viewer, evidence_bytes, save_original};
    use crate::captured::Kind;
    use base64::Engine;
    use std::sync::Arc;

    #[test]
    fn attachment_limits_check_decoded_bytes_and_reject_invalid_encoding() {
        let mut file = crux::dto::DecisionFile {
            path: "report.html".into(),
            media_type: "text/html".into(),
            base64: "!".into(),
        };
        assert!(matches!(
            evidence_bytes(&file),
            Err(EvidenceError::Decode { .. })
        ));
        file.base64 = base64::engine::general_purpose::STANDARD.encode(vec![0; EVIDENCE_BYTES + 1]);
        assert!(matches!(
            evidence_bytes(&file),
            Err(EvidenceError::TooLarge { .. })
        ));
    }

    #[test]
    fn saving_preserves_binary_bytes_and_reports_unwritable_destinations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        let bytes = [0, 255, 1, 128];
        save_original(&path, &bytes).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(save_original(dir.path(), &bytes).is_err());
    }

    #[test]
    fn attachment_media_types_select_the_preview_without_a_file_extension() {
        let viewer = Viewer::default();
        let html = viewer.document(
            "report",
            "review",
            b"<h1>Report</h1>",
            Some("text/html; charset=utf-8"),
        );
        assert_eq!(html.kind, Kind::Html);
        assert!(!html.is_image);
        let image = viewer.document("capture", "review", &[0xff, 0x00], Some("image/png"));
        assert!(image.is_image);
        assert_eq!(&*image.bytes, &[0xff, 0x00]);
        assert!(image.text().is_err());
    }

    #[test]
    fn expanded_diffs_parse_their_own_document_and_clear_when_replaced() {
        let mut viewer = Viewer::default();
        let patch = b"--- a/review.txt\n+++ b/review.txt\n@@ -1 +1 @@\n-before\n+after\n";
        viewer.expand(viewer.document("review.patch", "decision", patch, None));
        assert_eq!(viewer.diff.files().len(), 1);
        viewer.expand(viewer.document("report.html", "decision", b"<p>Report</p>", None));
        assert!(viewer.diff.files().is_empty());
    }

    #[test]
    fn svg_evidence_remains_readable_as_source_without_dropping_text() {
        let viewer = Viewer::default();
        let bytes = b"<svg><text>Evidence</text></svg>";
        for media in [None, Some("image/svg+xml")] {
            let document = viewer.document("chart.svg", "run", bytes, media);
            assert!(!document.is_image);
            assert_eq!(document.kind, Kind::Text);
            assert_eq!(document.text().unwrap().as_bytes(), bytes);
        }
    }

    #[test]
    fn save_names_discard_both_kinds_of_directory_separator() {
        let viewer = Viewer::default();
        for name in ["task/nested/report.html", "task\\report.html"] {
            assert_eq!(
                viewer.document(name, "run", b"", None).filename(),
                "report.html"
            );
        }
    }

    #[test]
    fn image_previews_decode_the_original_bytes_and_report_corrupt_images() {
        let mut viewer = Viewer::default();
        viewer.setup(Arc::new(|| {}));
        let bytes = include_bytes!("../assets/icon.png");
        let image = viewer.document("image.png", "run", bytes, None);
        let decoded = image.image.as_ref().unwrap();
        assert!(decoded.wait().is_ok());
        assert_eq!(&*image.bytes, bytes);
        viewer.run = Some(image);
        assert!(viewer.poll());
        assert!(!viewer.poll());
        let corrupt = viewer.document("broken.png", "run", b"invalid image", None);
        assert!(corrupt.image.as_ref().unwrap().wait().is_err());
        viewer.expand(corrupt);
        assert!(viewer.poll());
        assert!(!viewer.poll());
    }

    #[test]
    fn changing_profiles_drops_open_documents_and_saved_paths() {
        let mut viewer = Viewer::default();
        viewer.expanded = Some(viewer.document("report.html", "old profile", b"private", None));
        viewer.run = viewer.expanded.clone();
        viewer.saved = Some(Ok("private path".into()));
        viewer.clear();
        assert!(viewer.run.is_none());
        assert!(viewer.expanded.is_none());
        assert!(viewer.saved.is_none());
    }

    #[test]
    fn decision_attachments_deserialize_and_older_responses_still_work() {
        let old: crux::dto::DecisionInput = serde_json::from_str(r#"{"task":"review"}"#).unwrap();
        assert!(old.files.is_empty());
        let attached: crux::dto::DecisionInput = serde_json::from_str(r#"{"task":"review","files":[{"path":"report.html","media_type":"text/html","base64":"SGVsbG8="}]}"#).unwrap();
        assert_eq!(attached.files[0].path, "report.html");
        assert_eq!(attached.files[0].base64, "SGVsbG8=");
    }
}
