#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Refinement of recaps that hold supporting illustrations, with a deterministic provider.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bcode_recap::{
    analysis_contracts::{AnalysisRequest, AnalysisResponse, AnalysisStage, DetailedPolicy},
    composition::CompositionLimits,
    contracts::{
        Asset, AssetPath, Block, BlockContent, DOCUMENT_SCHEMA_VERSION, Depth, Evidence,
        GenerationIntent, RecapDocument, Section, Source, TimeRange, TranscriptSegment,
    },
    editorial::{ChapterGroup, EditionPlan},
    engine::{Engine, EngineError, EngineOptions, GenerateRequest, Stage},
    export::ExportBudget,
    generation::{Journal, refinement_attempt_id, refinement_id},
    media::{InspectionBudget, MediaBudget, MediaTools},
    model::{
        AnalysisFuture, ImageAsset, ModelError, ModelExecutor, ModelFuture, ModelRequest,
        ModelResponse,
    },
    model_configuration::{ModelConfiguration, ResumeModelConfiguration},
    passage_contracts::{PassageComposition, PassageReview, SourceUnit},
    process::Cancellation,
    source::{AcquisitionOptions, SourceInput},
    storage::DocumentStore,
    visual_context::IllustrationOrigin,
};

const RANGE: TimeRange = TimeRange {
    start_ms: 0,
    end_ms: 2000,
};

/// Writes a text, the source frame, and the illustrations in `keep`.
#[derive(Default)]
struct FakeProvider {
    keep: Vec<&'static str>,
    fail: AtomicBool,
    calls: AtomicUsize,
    /// Server that the saved model settings name, which the recovery identity does not cover.
    server: Mutex<Option<&'static str>>,
    /// Image IDs of the latest composition request.
    seen: Mutex<Vec<String>>,
}

impl FakeProvider {
    fn keeping(keep: &[&'static str]) -> Self {
        Self {
            keep: keep.to_vec(),
            ..Self::default()
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn compose(&self, images: &[ImageAsset], instructions: &str) -> Result<Vec<Block>, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.swap(false, Ordering::SeqCst) {
            return Err(ModelError::ExecutionFailed);
        }
        assert!(
            instructions.contains("external supporting"),
            "illustrations must be marked as external"
        );
        *self.seen.lock().unwrap() = images.iter().map(|image| image.asset_id.clone()).collect();
        let mut blocks = vec![
            Block {
                id: "text".into(),
                evidence_ids: vec!["speech".into()],
                content: BlockContent::Text {
                    text: "The queue holds 17 records.".into(),
                },
            },
            image_block("frame", vec!["evidence-frame".into()]),
        ];
        // As in the stored recap: an illustration has no source evidence.
        blocks.extend(self.keep.iter().map(|id| image_block(id, vec![])));
        Ok(blocks)
    }
}

impl ModelExecutor for FakeProvider {
    fn recovery_identity(&self) -> Option<String> {
        Some("fake-provider-v1".into())
    }

    fn resume_configuration(&self) -> Option<ResumeModelConfiguration> {
        let server = (*self.server.lock().unwrap())?;
        Some(ResumeModelConfiguration {
            version: 1,
            identity: self.recovery_identity()?,
            options: ModelConfiguration {
                config_path: std::path::PathBuf::new(),
                profile: None,
                context: None,
                model: None,
                provider: None,
                endpoint: Some(server.into()),
                auth_profile: None,
                max_output_tokens: 1000,
                timeout: Duration::from_secs(1),
            },
            selection_fingerprint: "same".into(),
            config_fingerprint: None,
        })
    }

    fn changed_configuration(&self, saved: &ResumeModelConfiguration) -> Option<String> {
        let server = *self.server.lock().unwrap();
        (saved.options.endpoint.as_deref() != server).then(|| "model settings".into())
    }

    fn execute<'a>(&'a self, request: ModelRequest, _: &'a Cancellation) -> ModelFuture<'a> {
        Box::pin(async move {
            let blocks = self.compose(&request.images, &request.instructions)?;
            Ok(ModelResponse {
                title: "Refined".into(),
                sections: vec![Section {
                    id: "chapter".into(),
                    title: "Queues".into(),
                    blocks,
                }],
                image_choices: std::iter::once("frame")
                    .chain(self.keep.iter().copied())
                    .map(|id| (id.to_owned(), "Helps".to_owned()))
                    .collect::<BTreeMap<_, _>>(),
            })
        })
    }

    fn execute_analysis<'a>(
        &'a self,
        request: AnalysisRequest,
        _: &'a Cancellation,
    ) -> AnalysisFuture<'a> {
        Box::pin(async move {
            match request.stage {
                AnalysisStage::PassageComposition => {
                    Ok(AnalysisResponse::PassageComposition(PassageComposition {
                        title: "Queues".into(),
                        blocks: self.compose(&request.images, &request.instructions)?,
                    }))
                }
                AnalysisStage::PassageReview => {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(AnalysisResponse::PassageReview(PassageReview {
                        findings: vec![],
                        limitations: vec![],
                    }))
                }
                stage => panic!("unexpected stage {stage:?}"),
            }
        })
    }
}

fn image_block(asset_id: &str, evidence_ids: Vec<String>) -> Block {
    Block {
        id: format!("{asset_id}-block"),
        evidence_ids,
        content: BlockContent::Image {
            asset_id: asset_id.into(),
            caption: format!("Shows {asset_id}"),
        },
    }
}

fn asset(id: &str, external: bool) -> Asset {
    Asset {
        illustration: external.then(|| IllustrationOrigin {
            page_url: format!("https://commons.wikimedia.org/wiki/File:{id}"),
            image_url: format!("https://upload.wikimedia.org/{id}.jpg"),
            attribution: format!("Author of {id}"),
            license: "CC BY 4.0".into(),
            license_url: "https://creativecommons.org/licenses/by/4.0/".into(),
            purpose: "Explains queues".into(),
        }),
        id: id.into(),
        path: AssetPath::new(format!("{id}.jpg")).unwrap(),
        mime_type: "image/jpeg".into(),
        range: RANGE,
    }
}

/// Store a first revision with a source frame and two illustrations.
fn illustrated(root: &Path, id: &str) -> (DocumentStore, RecapDocument) {
    let store = DocumentStore::new(root.join("store"), 1_000_000);
    let document = RecapDocument {
        schema_version: DOCUMENT_SCHEMA_VERSION,
        id: id.into(),
        revision: 1,
        title: "Queues".into(),
        source: Source {
            context: bcode_recap::source_context::SourceContext::default(),
            id: "video".into(),
            title: "Queues".into(),
            url: None,
            duration_ms: RANGE.end_ms,
        },
        intent: GenerationIntent::default(),
        transcript: vec![TranscriptSegment {
            id: "words".into(),
            range: RANGE,
            text: "The queue holds 17 records.".into(),
        }],
        evidence: vec![
            Evidence {
                id: "speech".into(),
                range: RANGE,
                transcript_segment_ids: vec!["words".into()],
            },
            Evidence {
                id: "evidence-frame".into(),
                range: RANGE,
                transcript_segment_ids: vec![],
            },
        ],
        assets: vec![
            asset("frame", false),
            asset("kept", true),
            asset("removed", true),
        ],
        sections: vec![Section {
            id: "chapter".into(),
            title: "Queues".into(),
            blocks: vec![
                image_block("frame", vec!["evidence-frame".into()]),
                image_block("kept", vec![]),
                image_block("removed", vec![]),
            ],
        }],
    };
    save(&store, &document);
    (store, document)
}

fn save(store: &DocumentStore, document: &RecapDocument) {
    store.save(document, None).unwrap();
    let assets = store.asset_directory(&document.id).unwrap();
    fs::create_dir(&assets).unwrap();
    for asset in &document.assets {
        let mut bytes = vec![0xff, 0xd8, 0xff];
        bytes.extend(asset.id.repeat(20).into_bytes());
        fs::write(assets.join(asset.path.as_str()), bytes).unwrap();
    }
}

fn options(root: &Path) -> EngineOptions {
    EngineOptions {
        transcription: None,
        acquisition: AcquisitionOptions {
            yt_dlp: "deliberately-unavailable-no-network".into(),
            workspace: root.into(),
            max_video_bytes: 1,
            max_duration_seconds: 1.0,
            caption_language: "en".into(),
            timeout: Duration::from_secs(1),
        },
        tools: MediaTools::default(),
        media: MediaBudget::default(),
        composition: CompositionLimits {
            // The CLI sets this to the number of source frames.
            images: 1,
            ..CompositionLimits::default()
        },
        detailed: DetailedPolicy::default(),
        inspection: InspectionBudget::default(),
        export: ExportBudget::default(),
    }
}

fn intent(depth: Depth, focus: &str) -> GenerationIntent {
    GenerationIntent {
        focus: Some(focus.into()),
        depth,
    }
}

const fn engine(
    executor: &FakeProvider,
    store: DocumentStore,
    options: EngineOptions,
) -> Engine<'_> {
    Engine {
        executor,
        store,
        options,
    }
}

#[tokio::test]
async fn refines_twice_and_resumes_an_interrupted_refinement_of_the_longest_id() {
    for depth in [Depth::Standard, Depth::Detailed] {
        let root = tempfile::tempdir().unwrap();
        let id = "x".repeat(128);
        let (store, first) = illustrated(root.path(), &id);
        let provider = FakeProvider::keeping(&["kept"]);
        let engine = engine(&provider, store.clone(), options(root.path()));

        let second = engine
            .refine(
                &id,
                intent(depth, "One"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(second.revision, 2);
        assert_eq!(*provider.seen.lock().unwrap(), ["frame", "kept", "removed"]);
        // The kept illustration has its complete origin; the removed one is gone.
        assert_eq!(second.assets, first.assets[..2]);
        let html = engine
            .export(&id, &Cancellation::default(), &mut |_| {})
            .unwrap()
            .html;
        assert!(html.contains("https://commons.wikimedia.org/wiki/File:kept"));
        assert!(!html.contains("File:removed"));

        // The provider fails, so whether it did the work is uncertain.
        provider.fail.store(true, Ordering::SeqCst);
        engine
            .refine(
                &id,
                intent(depth, "Two"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        let generation = refinement_id(&id, 3);
        assert_eq!(
            Journal::unfinished_refinement(store.generation_root(), &second),
            Some(generation.clone())
        );
        // Another focus gets its own attempt, and leaves the first one resumable.
        for _ in 0..2 {
            let cancel = Cancellation::default();
            engine
                .refine(&id, intent(depth, "Other"), &cancel, &mut |stage| {
                    if stage == Stage::Composition {
                        cancel.cancel();
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(
                Journal::unfinished_refinement(store.generation_root(), &second),
                Some(refinement_attempt_id(&id, 3, 2)),
                "the same focus continues its attempt"
            );
        }
        // Refining with the first focus continues the first attempt.
        engine
            .refine(
                &id,
                intent(depth, "Two"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(
            Journal::latest(store.generation_root()).unwrap(),
            generation
        );
        engine
            .resume_generation(&generation, &Cancellation::default(), &mut |_| {}, false)
            .await
            .unwrap_err();
        // Approved, but interrupted once more after the model work.
        let cancel = Cancellation::default();
        let interrupted = engine
            .resume_generation(
                &generation,
                &cancel,
                &mut |stage| {
                    if stage == Stage::Storage {
                        cancel.cancel();
                    }
                },
                true,
            )
            .await;
        assert!(matches!(interrupted, Err(EngineError::Cancelled)));
        assert_eq!(store.load(&id).unwrap(), second);

        let calls = provider.calls();
        let third = engine
            .resume_generation(&generation, &Cancellation::default(), &mut |_| {}, false)
            .await
            .unwrap();
        assert_eq!(provider.calls(), calls, "finished model work is reused");
        assert_eq!(third.revision, 3);
        assert_eq!(*provider.seen.lock().unwrap(), ["frame", "kept"]);
        assert_eq!(third.assets, second.assets);
        assert_eq!(store.load(&id).unwrap(), third);
    }
}

#[tokio::test]
async fn work_saved_with_other_model_settings_is_not_continued() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = illustrated(root.path(), "recap");
    let provider = FakeProvider::keeping(&["kept"]);
    let engine = engine(&provider, store.clone(), options(root.path()));
    let cancel = Cancellation::default();
    let refine = |cancel: Cancellation| {
        let engine = &engine;
        async move {
            let stop = cancel.clone();
            engine
                .refine(
                    "recap",
                    intent(Depth::Standard, "One"),
                    &cancel,
                    &mut |stage| {
                        if stage == Stage::Storage {
                            stop.cancel();
                        }
                    },
                )
                .await
        }
    };
    let saved = |id: &str| {
        Journal::model_configuration(store.generation_root(), id)
            .unwrap()
            .unwrap()
            .options
            .endpoint
    };

    // A refinement stops after its call to one server. Then another one is configured.
    *provider.server.lock().unwrap() = Some("one");
    refine(Cancellation::default()).await.unwrap_err();
    assert_eq!(provider.calls(), 1);
    *provider.server.lock().unwrap() = Some("two");
    refine(Cancellation::default()).await.unwrap_err();
    assert_eq!(provider.calls(), 2, "the answer of the first is not reused");
    assert_eq!(saved("recap-r2").as_deref(), Some("one"));
    assert_eq!(saved("recap-r2.2").as_deref(), Some("two"));
    // With the first server again, its attempt continues.
    *provider.server.lock().unwrap() = Some("one");
    refine(Cancellation::default()).await.unwrap_err();
    assert_eq!(provider.calls(), 2);

    // A creation is refused under the same ID, also when it is repeated.
    let request = GenerateRequest {
        id: "new".into(),
        source_id: "new".into(),
        source_title: "New".into(),
        input: SourceInput::Local(root.path().join("missing.mp4")),
        transcript: None,
        intent: GenerationIntent::default(),
    };
    let create = async || engine.generate(&request, &cancel, &mut |_| {}).await;
    let error = create().await.unwrap_err().to_string();
    assert!(!error.contains("resumed"), "{error}");
    *provider.server.lock().unwrap() = Some("two");
    for _ in 0..2 {
        let error = create().await.unwrap_err().to_string();
        assert!(error.contains("its model settings changed"), "{error}");
        assert_eq!(saved("new").as_deref(), Some("one"));
    }
    // Resuming is where the caller may choose other settings.
    let error = engine
        .resume_generation("new", &cancel, &mut |_| {}, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("resumed"), "{error}");
    assert_eq!(saved("new").as_deref(), Some("two"));
}

#[tokio::test]
async fn a_refinement_that_cannot_be_resumed_does_not_block_the_recap() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = illustrated(root.path(), "recap");
    let provider = FakeProvider::keeping(&["kept"]);
    let engine = engine(&provider, store.clone(), options(root.path()));
    let cancel = Cancellation::default();
    let one = || intent(Depth::Standard, "One");
    let generations = store.generation_root().join("generations");
    let header = |attempt| {
        generations
            .join(refinement_attempt_id("recap", 2, attempt))
            .join("status.json")
    };

    // The first attempt does not finish, and its header is damaged.
    provider.fail.store(true, Ordering::SeqCst);
    engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap_err();
    fs::write(header(1), b"damaged").unwrap();

    // The same focus starts a second one, which stops at an unresolved call.
    provider.fail.store(true, Ordering::SeqCst);
    engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap_err();
    let calls = provider.calls();
    let unresolved = engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap_err();
    assert!(unresolved.to_string().contains("unresolved"));
    assert_eq!(provider.calls(), calls);

    // Starting again leaves both as they are.
    let second = fs::read(header(2)).unwrap();
    let refined = engine
        .restart_refinement("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(refined.revision, 2);
    assert_eq!(store.load("recap").unwrap(), refined);
    assert!(header(3).exists());
    assert_eq!(fs::read(header(1)).unwrap(), b"damaged");
    assert_eq!(fs::read(header(2)).unwrap(), second);
}

#[tokio::test]
async fn an_attempt_for_another_recap_of_the_same_id_is_not_continued() {
    let root = tempfile::tempdir().unwrap();
    let (store, first) = illustrated(root.path(), "recap");
    let provider = FakeProvider::keeping(&["kept"]);
    let engine = engine(&provider, store.clone(), options(root.path()));
    let cancel = Cancellation::default();
    let one = || intent(Depth::Standard, "One");
    engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap();

    fs::remove_file(root.path().join("store/recap.json")).unwrap();
    let mut other = first;
    other.title = "Another recap".into();
    store.save(&other, None).unwrap();
    let refined = engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(refined.revision, 2);
}

#[tokio::test]
async fn refining_again_continues_the_newest_attempt_after_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let (store, _) = illustrated(root.path(), "recap");
    let provider = FakeProvider::keeping(&["kept"]);
    let engine = engine(&provider, store.clone(), options(root.path()));
    let cancel = Cancellation::default();
    let one = || intent(Depth::Standard, "One");

    // The first attempt stops at an unresolved call.
    provider.fail.store(true, Ordering::SeqCst);
    engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap_err();

    // The restarted one stops after its finished call. While it runs, no other may start.
    let stop = Cancellation::default();
    let mut busy = None;
    engine
        .restart_refinement("recap", one(), &stop, &mut |stage| {
            if stage == Stage::Storage {
                let mut ignored = |_| {};
                let mut nested =
                    std::pin::pin!(engine.refine("recap", one(), &cancel, &mut ignored));
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                busy = Some(nested.as_mut().poll(&mut context));
                stop.cancel();
            }
        })
        .await
        .unwrap_err();
    let Some(std::task::Poll::Ready(Err(busy))) = busy else {
        panic!("a second refinement started: {busy:?}");
    };
    assert!(busy.to_string().contains("already running"), "{busy}");
    let calls = provider.calls();
    assert_eq!(calls, 2);

    let refined = engine
        .refine("recap", one(), &cancel, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(provider.calls(), calls, "the finished call is reused");
    assert_eq!(store.load("recap").unwrap(), refined);
    let attempts = store.generation_root().join("generations");
    assert!(!attempts.join(refinement_attempt_id("recap", 2, 3)).exists());
}

#[tokio::test]
async fn missing_picture_is_named_before_any_model_call_or_checkpoint() {
    for missing in ["frame", "kept"] {
        let root = tempfile::tempdir().unwrap();
        let (store, first) = illustrated(root.path(), "recap");
        let picture = store
            .asset_directory("recap")
            .unwrap()
            .join(format!("{missing}.jpg"));
        let bytes = fs::read(&picture).unwrap();
        fs::remove_file(&picture).unwrap();
        let provider = FakeProvider::keeping(&["kept"]);
        let engine = engine(&provider, store.clone(), options(root.path()));
        let error = engine
            .refine(
                "recap",
                intent(Depth::Standard, "One"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("recap.assets/{missing}.jpg")),
            "{error}"
        );
        assert_eq!(provider.calls(), 0);
        assert_eq!(store.load("recap").unwrap(), first);
        // No checkpoint holds the failed attempt, so another focus may follow.
        fs::write(&picture, bytes).unwrap();
        engine
            .refine(
                "recap",
                intent(Depth::Standard, "Two"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn illustration_beyond_the_byte_budget_can_still_be_kept() {
    for (depth, in_flight) in [
        (Depth::Standard, false),
        (Depth::Detailed, false),
        (Depth::Detailed, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let (store, first) = illustrated(root.path(), "recap");
        let provider = FakeProvider::keeping(&["kept"]);
        let mut options = options(root.path());
        // Exactly the source frame fits.
        let frame = store
            .read_asset("recap", &first.assets[0], 1000)
            .unwrap()
            .len();
        if in_flight {
            let allowances = &options.detailed.allowances;
            options.detailed.max_in_flight_bytes =
                allowances.max_input_bytes + allowances.max_response_bytes + frame;
        } else {
            options.composition.image_bytes = frame;
        }
        let engine = engine(&provider, store, options);
        let refined = engine
            .refine(
                "recap",
                intent(depth, "One"),
                &Cancellation::default(),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(*provider.seen.lock().unwrap(), ["frame"]);
        assert_eq!(refined.assets, first.assets[..2]);
    }
}

/// Writes one passage per window and groups the first two windows into one chapter, as the
/// editorial pass does for a source with a description.
#[derive(Default)]
struct ChapterProvider {
    /// Windows whose passage copies the picture from its previous section.
    naming: Vec<&'static str>,
    /// Put the picture before the text.
    first: bool,
    /// Illustrations offered to each window.
    offered: Mutex<BTreeMap<String, Vec<String>>>,
}

impl ModelExecutor for ChapterProvider {
    fn recovery_identity(&self) -> Option<String> {
        Some("chapter-provider-v1".into())
    }

    fn execute<'a>(&'a self, _: ModelRequest, _: &'a Cancellation) -> ModelFuture<'a> {
        panic!("Detailed uses the staged interface")
    }

    fn execute_analysis<'a>(
        &'a self,
        request: AnalysisRequest,
        _: &'a Cancellation,
    ) -> AnalysisFuture<'a> {
        Box::pin(async move {
            match request.stage {
                AnalysisStage::PassageComposition => Ok(self.passage(&request)),
                AnalysisStage::PassageReview => {
                    Ok(AnalysisResponse::PassageReview(PassageReview {
                        findings: vec![],
                        limitations: vec![],
                    }))
                }
                AnalysisStage::EditionPlan => {
                    let ids: Vec<String> = request.input["accepted_passages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|passage| passage["id"].as_str().unwrap().to_owned())
                        .collect();
                    assert_eq!(ids.len(), 3);
                    let group = |title: &str, ids: &[String]| ChapterGroup {
                        title: title.into(),
                        section_ids: ids.to_vec(),
                    };
                    Ok(AnalysisResponse::EditionPlan(EditionPlan {
                        chapters: vec![group("Queues", &ids[..2]), group("Later", &ids[2..])],
                    }))
                }
                stage => panic!("unexpected stage {stage:?}"),
            }
        })
    }
}

impl ChapterProvider {
    fn passage(&self, request: &AnalysisRequest) -> AnalysisResponse {
        let unit: SourceUnit =
            serde_json::from_value(request.input["source_unit"].clone()).unwrap();
        let previous: Section =
            serde_json::from_value(request.input["previous_passage_context_only"].clone()).unwrap();
        let offered: Vec<_> = unit
            .primary
            .assets
            .iter()
            .filter(|asset| asset.illustration.is_some())
            .map(|asset| asset.id.clone())
            .collect();
        for id in &offered {
            assert!(request.images.iter().any(|image| &image.asset_id == id));
        }
        assert_eq!(
            !offered.is_empty(),
            request.instructions.contains("external supporting")
        );
        self.offered
            .lock()
            .unwrap()
            .insert(unit.id.clone(), offered);

        let cue = &unit.primary.transcript[0];
        let mut blocks = vec![Block {
            id: "text".into(),
            evidence_ids: vec![format!("speech-{}", cue.id)],
            content: BlockContent::Text {
                text: cue.text.clone(),
            },
        }];
        if unit.id == "window-1" {
            blocks.push(image_block("frame", vec!["evidence-frame".into()]));
        }
        if self.naming.contains(&unit.id.as_str()) {
            let mut copied = previous
                .blocks
                .iter()
                .find(|block| shows(block, "picture"))
                .expect("the previous section shows the picture")
                .clone();
            // Evidence of a third passage must not matter for an illustration.
            copied.evidence_ids = vec!["speech-words-2".into()];
            blocks.insert(if self.first { 0 } else { blocks.len() }, copied);
        }
        AnalysisResponse::PassageComposition(PassageComposition {
            title: cue.text.clone(),
            blocks,
        })
    }
}

fn shows(block: &Block, id: &str) -> bool {
    matches!(&block.content, BlockContent::Image { asset_id, .. } if asset_id == id)
}

/// Store a recap as creation leaves it: a chapter over two windows, with its picture at the
/// end but with the time range of its first evidence, and a later chapter with its own
/// picture. A source frame lies on the border of both chapters.
fn chaptered(root: &Path) -> DocumentStore {
    let (store, mut document) = illustrated(&root.join("template"), "template");
    drop(store);
    let window = |index: u64| TimeRange {
        start_ms: index * 1000,
        end_ms: (index + 1) * 1000,
    };
    let border = TimeRange {
        start_ms: 1500,
        end_ms: 2500,
    };
    document.id = "recap".into();
    document.source.duration_ms = 3000;
    document.source.context.description = "A talk about queues.".into();
    document.transcript = (0..3)
        .map(|index| TranscriptSegment {
            id: format!("words-{index}"),
            range: window(index),
            text: format!("Point {index}."),
        })
        .collect();
    document.evidence = document
        .transcript
        .iter()
        .map(|cue| Evidence {
            id: format!("speech-{}", cue.id),
            range: cue.range,
            transcript_segment_ids: vec![cue.id.clone()],
        })
        .chain(std::iter::once(Evidence {
            id: "evidence-frame".into(),
            range: border,
            transcript_segment_ids: vec![],
        }))
        .collect();
    document.assets = vec![
        Asset {
            range: border,
            ..asset("frame", false)
        },
        Asset {
            range: window(0),
            ..asset("picture", true)
        },
        Asset {
            range: window(2),
            ..asset("later", true)
        },
    ];
    let text = |index: u64| Block {
        id: format!("passage-window-{index}-b0"),
        evidence_ids: vec![format!("speech-words-{index}")],
        content: BlockContent::Text {
            text: format!("Point {index}."),
        },
    };
    document.sections = vec![
        Section {
            id: "edition-chapter-0".into(),
            title: "Queues".into(),
            blocks: vec![
                text(0),
                text(1),
                image_block("frame", vec!["evidence-frame".into()]),
                image_block("picture", vec![]),
            ],
        },
        Section {
            id: "edition-chapter-1".into(),
            title: "Later".into(),
            blocks: vec![text(2), image_block("later", vec![])],
        },
    ];
    let store = DocumentStore::new(root.join("store"), 1_000_000);
    save(&store, &document);
    store
}

async fn refine_chapters(
    root: &Path,
    store: &DocumentStore,
    provider: &ChapterProvider,
) -> RecapDocument {
    let mut options = options(root);
    options.detailed.window_duration_ms = 1000;
    options.detailed.window_overlap_ms = 0;
    Engine {
        executor: provider,
        store: store.clone(),
        options,
    }
    .refine(
        "recap",
        intent(Depth::Detailed, "Queues"),
        &Cancellation::default(),
        &mut |_| {},
    )
    .await
    .unwrap()
}

/// Blocks that show the picture, by the passage that holds them.
fn placements(document: &RecapDocument) -> Vec<&str> {
    document
        .sections
        .iter()
        .flat_map(|section| &section.blocks)
        .filter(|block| shows(block, "picture"))
        .map(|block| {
            assert_eq!(block.evidence_ids, Vec::<String>::new());
            block.id.rsplit_once('-').unwrap().0
        })
        .collect()
}

#[tokio::test]
async fn picture_of_a_chapter_over_two_windows_stays_beside_its_passage() {
    for naming in [vec!["window-1"], vec!["window-0", "window-1"]] {
        let root = tempfile::tempdir().unwrap();
        let store = chaptered(root.path());
        // The second round puts the picture before its text, where the first passage is
        // nearer. The third shows that it stays even then.
        for first in [false, true, false] {
            let provider = ChapterProvider {
                naming: naming.clone(),
                first,
                ..ChapterProvider::default()
            };
            let refined = refine_chapters(root.path(), &store, &provider).await;
            assert_eq!(placements(&refined), ["passage-window-1"], "{naming:?}");
            assert!(refined.is_illustration("picture"));
            let offered = provider.offered.lock().unwrap();
            assert_eq!(offered["window-0"], ["picture"]);
            assert_eq!(offered["window-1"], ["picture"]);
            // The border frame does not tie the last window to the first chapter.
            assert!(!offered["window-2"].iter().any(|id| id == "picture"));
            drop(offered);
        }
    }
}

#[tokio::test]
async fn picture_moves_or_goes_when_its_passage_stops_naming_it() {
    for (naming, expected) in [
        (vec!["window-0"], vec!["passage-window-0"]),
        (vec![], vec![]),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = chaptered(root.path());
        let provider = ChapterProvider {
            naming,
            ..ChapterProvider::default()
        };
        let refined = refine_chapters(root.path(), &store, &provider).await;
        assert_eq!(placements(&refined), expected);
        assert_eq!(refined.is_illustration("picture"), !expected.is_empty());
        assert_eq!(provider.offered.lock().unwrap()["window-2"], ["later"]);
    }
}
