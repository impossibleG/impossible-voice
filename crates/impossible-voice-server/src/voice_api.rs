//! Bounded HTTP and WebSocket Voice API transports.

use std::{fmt, sync::Arc, time::Duration};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        Multipart, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use impossible_server_core::{CancellationToken, RequestContext, ServerLimits};
use impossible_voice_audio::{AudioLimits, MonoPcm};
use impossible_voice_stt::{StreamingSession, TimedTranscript, Transcript, TranscriptKind};
use impossible_voice_tts::Synthesis;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::transcript_format::{self, VerboseTranscription};

const MAX_MULTIPART_FIELD_BYTES: usize = 64 * 1024;
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_WS_SESSION_SECONDS: u64 = 5 * 60;
const TTS_CHUNK_BYTES: usize = 32 * 1024;

/// Sanitized error returned by a local Voice backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceBackendError {
    /// The request is invalid.
    InvalidInput,
    /// The bounded engine capacity is occupied.
    Busy,
    /// The request was cancelled or disconnected.
    Cancelled,
    /// The request deadline elapsed.
    DeadlineExceeded,
    /// A local engine failed.
    Engine,
}

/// Incremental STT operation used by realtime transports.
pub trait RealtimeTranscriber: Send {
    /// Appends one raw little-endian PCM16 frame.
    ///
    /// # Errors
    /// Returns a sanitized input, capacity, cancellation, deadline, or engine failure.
    fn push_pcm16(&mut self, bytes: &[u8]) -> Result<Vec<Transcript>, VoiceBackendError>;
    /// Commits the remaining audio and returns a final transcript.
    ///
    /// # Errors
    /// Returns a sanitized input, cancellation, deadline, or engine failure.
    fn finish(self: Box<Self>) -> Result<Transcript, VoiceBackendError>;
}

impl RealtimeTranscriber for StreamingSession {
    fn push_pcm16(&mut self, bytes: &[u8]) -> Result<Vec<Transcript>, VoiceBackendError> {
        StreamingSession::push_pcm16(self, bytes).map_err(map_stt_error)
    }

    fn finish(self: Box<Self>) -> Result<Transcript, VoiceBackendError> {
        StreamingSession::finish(*self).map_err(map_stt_error)
    }
}

/// Transport-independent local Voice operation boundary.
pub trait VoiceBackend: Send + Sync + 'static {
    /// Transcribes a complete validated recording.
    ///
    /// # Errors
    /// Returns a sanitized input, capacity, cancellation, deadline, or engine failure.
    fn transcribe(
        &self,
        audio: &MonoPcm,
        context: &RequestContext,
    ) -> Result<String, VoiceBackendError>;

    /// Transcribes a complete validated recording with word timings.
    ///
    /// Backends that cannot report timings return the text with no words; transports then fall
    /// back to one segment spanning the recording.
    ///
    /// # Errors
    /// Returns a sanitized input, capacity, cancellation, deadline, or engine failure.
    fn transcribe_timed(
        &self,
        audio: &MonoPcm,
        context: &RequestContext,
    ) -> Result<TimedTranscript, VoiceBackendError> {
        Ok(TimedTranscript {
            text: self.transcribe(audio, context)?,
            duration_seconds: duration_seconds(audio),
            words: Vec::new(),
        })
    }

    /// Synthesizes a complete recording with the curated voice.
    ///
    /// # Errors
    /// Returns a sanitized input, capacity, cancellation, deadline, or engine failure.
    fn synthesize(
        &self,
        text: &str,
        speed: f32,
        context: &RequestContext,
    ) -> Result<Synthesis, VoiceBackendError>;

    /// Opens one bounded realtime STT session.
    ///
    /// # Errors
    /// Returns a sanitized input, capacity, cancellation, deadline, or engine failure.
    fn start_transcription(
        &self,
        sample_rate: u32,
        context: RequestContext,
    ) -> Result<Box<dyn RealtimeTranscriber>, VoiceBackendError>;
}

#[allow(clippy::cast_precision_loss)]
fn duration_seconds(audio: &MonoPcm) -> f32 {
    audio.samples().len() as f32 / audio.sample_rate() as f32
}

fn map_stt_error(error: impossible_voice_stt::SttError) -> VoiceBackendError {
    use impossible_voice_stt::SttError;
    match error {
        SttError::InvalidInput | SttError::Audio => VoiceBackendError::InvalidInput,
        SttError::Busy => VoiceBackendError::Busy,
        SttError::Cancelled => VoiceBackendError::Cancelled,
        SttError::DeadlineExceeded => VoiceBackendError::DeadlineExceeded,
        SttError::Engine => VoiceBackendError::Engine,
    }
}

pub(crate) fn map_tts_error(error: impossible_voice_tts::TtsError) -> VoiceBackendError {
    use impossible_voice_tts::TtsError;
    match error {
        TtsError::InvalidInput | TtsError::Output => VoiceBackendError::InvalidInput,
        TtsError::Busy => VoiceBackendError::Busy,
        TtsError::Cancelled => VoiceBackendError::Cancelled,
        TtsError::DeadlineExceeded => VoiceBackendError::DeadlineExceeded,
        TtsError::Engine => VoiceBackendError::Engine,
    }
}

#[derive(Clone)]
struct ApiState {
    backend: Arc<dyn VoiceBackend>,
    sessions: Arc<Semaphore>,
}

/// Builds versioned HTTP and WebSocket routes over a loaded local backend.
pub fn routes(backend: Arc<dyn VoiceBackend>, limits: ServerLimits) -> Router {
    let state = ApiState {
        backend: Arc::clone(&backend),
        sessions: Arc::new(Semaphore::new(limits.max_concurrent_requests())),
    };
    Router::new()
        .route("/v1/audio/transcriptions", post(openai_transcription))
        .route("/api/v1/transcriptions", post(native_transcription))
        .route("/v1/audio/speech", post(speech))
        .route("/api/v1/speech", post(speech))
        .route("/api/v1/realtime", get(realtime))
        .with_state(state)
        .merge(crate::mcp::routes(backend))
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Debug, Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: &'static str,
}

impl ApiError {
    const fn invalid(message: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request",
            message,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                error: ErrorDetail {
                    code: self.code,
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

impl From<VoiceBackendError> for ApiError {
    fn from(error: VoiceBackendError) -> Self {
        match error {
            VoiceBackendError::InvalidInput => Self::invalid("voice input is invalid"),
            VoiceBackendError::Busy => Self {
                status: StatusCode::TOO_MANY_REQUESTS,
                code: "overloaded",
                message: "voice capacity is busy",
            },
            VoiceBackendError::Cancelled => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "cancelled",
                message: "the request was cancelled",
            },
            VoiceBackendError::DeadlineExceeded => Self {
                status: StatusCode::GATEWAY_TIMEOUT,
                code: "deadline_exceeded",
                message: "the request deadline was exceeded",
            },
            VoiceBackendError::Engine => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "engine_error",
                message: "the local voice engine failed",
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct TranscriptionResponse {
    text: String,
}

async fn native_transcription(
    State(state): State<ApiState>,
    Extension(context): Extension<RequestContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<TranscriptionResponse>, ApiError> {
    let audio = decode_http_audio(&headers, &body)?;
    transcribe(state, context, audio).await
}

async fn openai_transcription(
    State(state): State<ApiState>,
    Extension(context): Extension<RequestContext>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let form = TranscriptionForm::read(multipart).await?;
    let audio = decode_audio(
        multipart_audio_type(form.content_type.as_deref(), &form.audio),
        form.sample_rate,
        &form.audio,
    )?;
    if matches!(
        form.response_format,
        TranscriptFormat::Json | TranscriptFormat::Text
    ) {
        let Json(TranscriptionResponse { text }) = transcribe(state, context, audio).await?;
        return Ok(if form.response_format == TranscriptFormat::Text {
            plain(text, "text/plain; charset=utf-8")
        } else {
            Json(TranscriptionResponse { text }).into_response()
        });
    }
    let timed =
        tokio::task::spawn_blocking(move || state.backend.transcribe_timed(&audio, &context))
            .await
            .map_err(|_| ApiError::from(VoiceBackendError::Engine))??;
    Ok(match form.response_format {
        TranscriptFormat::Srt => plain(
            transcript_format::srt(&transcript_format::segments(&timed)),
            "text/plain; charset=utf-8",
        ),
        TranscriptFormat::Vtt => plain(
            transcript_format::vtt(&transcript_format::segments(&timed)),
            "text/vtt; charset=utf-8",
        ),
        TranscriptFormat::Json | TranscriptFormat::Text | TranscriptFormat::VerboseJson => {
            Json(VerboseTranscription::new(timed, form.word_timestamps)).into_response()
        }
    })
}

fn plain(body: String, content_type: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// Output shape requested by an OpenAI-compatible transcription client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptFormat {
    Json,
    Text,
    VerboseJson,
    Srt,
    Vtt,
}

impl TranscriptFormat {
    fn parse(bytes: &[u8]) -> Result<Self, ApiError> {
        Ok(
            match form_text(bytes, 32, "response_format is unsupported")? {
                "json" => Self::Json,
                "text" => Self::Text,
                "verbose_json" => Self::VerboseJson,
                "srt" => Self::Srt,
                "vtt" => Self::Vtt,
                _ => {
                    return Err(ApiError::invalid(
                        "response_format must be json, text, verbose_json, srt, or vtt",
                    ));
                }
            },
        )
    }
}

/// Reads one `timestamp_granularities[]` value.
fn parse_granularity(bytes: &[u8]) -> Result<&'static str, ApiError> {
    match form_text(bytes, 16, "timestamp_granularities is unsupported")? {
        "segment" => Ok("segment"),
        "word" => Ok("word"),
        _ => Err(ApiError::invalid(
            "timestamp_granularities must be segment or word",
        )),
    }
}

/// Validated fields of one OpenAI-compatible multipart transcription request.
#[derive(Debug)]
struct TranscriptionForm {
    content_type: Option<String>,
    audio: Bytes,
    sample_rate: Option<u32>,
    response_format: TranscriptFormat,
    word_timestamps: bool,
}

impl TranscriptionForm {
    async fn read(mut multipart: Multipart) -> Result<Self, ApiError> {
        let mut audio = None;
        let mut sample_rate = None;
        let mut response_format = None;
        let mut granularities = Vec::new();
        let mut seen = Vec::<String>::new();
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|_| ApiError::invalid("multipart body is malformed"))?
        {
            let name = field.name().unwrap_or_default().to_owned();
            let content_type = field.content_type().map(str::to_owned);
            let bytes = field
                .bytes()
                .await
                .map_err(|_| ApiError::invalid("multipart field is malformed"))?;
            if matches!(
                name.as_str(),
                "timestamp_granularities[]" | "timestamp_granularities"
            ) {
                let granularity = parse_granularity(&bytes)?;
                if !granularities.contains(&granularity) {
                    granularities.push(granularity);
                }
                continue;
            }
            if seen.contains(&name) {
                return Err(ApiError::invalid(
                    "multipart field is unsupported or duplicated",
                ));
            }
            match name.as_str() {
                "file" => audio = Some((content_type, bytes)),
                "sample_rate" => {
                    sample_rate = Some(
                        form_text(&bytes, 16, "sample_rate is malformed")?
                            .parse::<u32>()
                            .map_err(|_| ApiError::invalid("sample_rate is malformed"))?,
                    );
                }
                "response_format" => response_format = Some(TranscriptFormat::parse(&bytes)?),
                "language" => {
                    let language = form_text(&bytes, 32, "language is malformed")?;
                    if !is_english(language) {
                        return Err(ApiError::invalid(
                            "language is unsupported; the curated model is English-only",
                        ));
                    }
                }
                "temperature" => {
                    // Decoding is greedy, so any valid temperature gives the same result.
                    let temperature = form_text(&bytes, 16, "temperature is malformed")?
                        .parse::<f32>()
                        .map_err(|_| ApiError::invalid("temperature is malformed"))?;
                    if !(0.0..=1.0).contains(&temperature) {
                        return Err(ApiError::invalid("temperature must be between 0 and 1"));
                    }
                }
                // Accepted for compatibility: the curated model is always used and takes no
                // prompt.
                "model" | "prompt" => {
                    form_text(
                        &bytes,
                        MAX_MULTIPART_FIELD_BYTES,
                        "multipart field is malformed",
                    )?;
                }
                _ => {
                    return Err(ApiError::invalid(
                        "multipart field is unsupported or duplicated",
                    ));
                }
            }
            seen.push(name);
        }
        let (content_type, audio) = audio.ok_or_else(|| ApiError::invalid("file is required"))?;
        let response_format = response_format.unwrap_or(TranscriptFormat::Json);
        if !granularities.is_empty() && response_format != TranscriptFormat::VerboseJson {
            return Err(ApiError::invalid(
                "timestamp_granularities requires response_format verbose_json",
            ));
        }
        Ok(Self {
            content_type,
            audio,
            sample_rate,
            response_format,
            word_timestamps: granularities.contains(&"word"),
        })
    }
}

/// Reads one bounded UTF-8 form value.
fn form_text<'a>(
    bytes: &'a [u8],
    max_bytes: usize,
    message: &'static str,
) -> Result<&'a str, ApiError> {
    if bytes.len() > max_bytes {
        return Err(ApiError::invalid(message));
    }
    std::str::from_utf8(bytes)
        .map(str::trim)
        .map_err(|_| ApiError::invalid(message))
}

/// Accepts ISO 639-1 `en`, a regional `en-*` tag, or `english`, in any case.
fn is_english(language: &str) -> bool {
    let primary = language.split(['-', '_']).next().unwrap_or_default();
    primary.eq_ignore_ascii_case("en") || language.eq_ignore_ascii_case("english")
}

/// Resolves the media type of an uploaded file.
///
/// Many OpenAI-compatible clients upload files as `application/octet-stream` or with no part
/// type at all. A RIFF/WAVE header is unambiguous, so such uploads are read as WAV; raw PCM
/// still needs an explicit type and sample rate.
fn multipart_audio_type<'a>(declared: Option<&'a str>, bytes: &[u8]) -> &'a str {
    let generic = declared.is_none_or(|value| {
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/octet-stream")
    });
    let is_wav = bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE";
    if generic && is_wav {
        "audio/wav"
    } else {
        declared.unwrap_or("application/octet-stream")
    }
}

async fn transcribe(
    state: ApiState,
    context: RequestContext,
    audio: MonoPcm,
) -> Result<Json<TranscriptionResponse>, ApiError> {
    let result = tokio::task::spawn_blocking(move || state.backend.transcribe(&audio, &context))
        .await
        .map_err(|_| ApiError::from(VoiceBackendError::Engine))??;
    Ok(Json(TranscriptionResponse { text: result }))
}

fn decode_http_audio(headers: &HeaderMap, bytes: &[u8]) -> Result<MonoPcm, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::invalid("content-type is required"))?;
    let sample_rate = headers
        .get("x-audio-sample-rate")
        .and_then(|value| value.to_str().ok())
        .map(str::parse::<u32>)
        .transpose()
        .map_err(|_| ApiError::invalid("sample rate is malformed"))?;
    decode_audio(content_type, sample_rate, bytes)
}

fn decode_audio(
    content_type: &str,
    explicit_rate: Option<u32>,
    bytes: &[u8],
) -> Result<MonoPcm, ApiError> {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(media_type.as_str(), "audio/wav" | "audio/x-wav") {
        if explicit_rate.is_some() {
            return Err(ApiError::invalid("WAV sample rate is embedded in the file"));
        }
        MonoPcm::from_wav(bytes, AudioLimits::default())
            .map_err(|_| ApiError::invalid("WAV audio is invalid"))
    } else if matches!(media_type.as_str(), "audio/pcm" | "audio/l16") {
        let parameter_rate = content_type.split(';').skip(1).find_map(|parameter| {
            let (key, value) = parameter.trim().split_once('=')?;
            key.eq_ignore_ascii_case("rate")
                .then(|| value.trim().parse::<u32>().ok())
                .flatten()
        });
        let rate = explicit_rate
            .or(parameter_rate)
            .ok_or_else(|| ApiError::invalid("raw PCM sample rate is required"))?;
        MonoPcm::from_pcm16_le(bytes, rate, AudioLimits::default())
            .map_err(|_| ApiError::invalid("raw PCM16 audio is invalid"))
    } else {
        Err(ApiError::invalid("audio content type is unsupported"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeechRequest {
    input: String,
    #[serde(default = "default_speed")]
    speed: f32,
    #[serde(default = "default_format")]
    response_format: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    voice: Option<String>,
}

const fn default_speed() -> f32 {
    1.0
}

fn default_format() -> String {
    "wav".to_owned()
}

async fn speech(
    State(state): State<ApiState>,
    Extension(context): Extension<RequestContext>,
    Json(request): Json<SpeechRequest>,
) -> Result<Response, ApiError> {
    if request
        .model
        .as_deref()
        .is_some_and(|model| model != "impossible-voice-tts")
        || request
            .voice
            .as_deref()
            .is_some_and(|voice| voice != "kristin")
    {
        return Err(ApiError::invalid("model or voice is unsupported"));
    }
    let format = request.response_format;
    if !matches!(format.as_str(), "wav" | "pcm") {
        return Err(ApiError::invalid("response_format must be wav or pcm"));
    }
    let synthesis = tokio::task::spawn_blocking(move || {
        state
            .backend
            .synthesize(&request.input, request.speed, &context)
    })
    .await
    .map_err(|_| ApiError::from(VoiceBackendError::Engine))??;
    let sample_rate = synthesis.audio().sample_rate();
    let (content_type, bytes) = if format == "wav" {
        (
            "audio/wav",
            synthesis
                .wav()
                .map_err(|_| ApiError::from(VoiceBackendError::Engine))?,
        )
    } else {
        ("audio/pcm", synthesis.pcm16())
    };
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .map_err(|_| ApiError::from(VoiceBackendError::Engine))?,
    );
    response.headers_mut().insert(
        "x-audio-sample-rate",
        sample_rate
            .to_string()
            .parse()
            .map_err(|_| ApiError::from(VoiceBackendError::Engine))?,
    );
    response
        .headers_mut()
        .insert("x-audio-channels", header::HeaderValue::from_static("1"));
    response.headers_mut().insert(
        "x-audio-format",
        header::HeaderValue::from_static("pcm_s16le"),
    );
    Ok(response)
}

async fn realtime(
    State(state): State<ApiState>,
    Extension(request): Extension<RequestContext>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let permit = state
        .sessions
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::from(VoiceBackendError::Busy))?;
    let token = CancellationToken::new();
    let context = RequestContext::new(
        request.id(),
        token.clone(),
        Some(Duration::from_secs(MAX_WS_SESSION_SECONDS)),
    )
    .map_err(|_| ApiError::invalid("session deadline is invalid"))?;
    Ok(upgrade
        .max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| websocket_session(socket, state, context, token, permit)))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ClientEvent {
    SessionStart {
        mode: SessionMode,
        sample_rate: Option<u32>,
    },
    AudioAppend {
        bytes: usize,
    },
    AudioCommit,
    SpeechGenerate {
        input: String,
        #[serde(default = "default_speed")]
        speed: f32,
    },
    Cancel,
    Ping,
    Close,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SessionMode {
    Stt,
    Tts,
}

#[derive(Debug, Serialize)]
struct ServerEvent<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    session_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channels: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunking: Option<&'a str>,
}

struct SessionState {
    mode: Option<SessionMode>,
    pending_audio: Option<usize>,
    transcriber: Option<Box<dyn RealtimeTranscriber>>,
    completed: bool,
    failure: Option<VoiceBackendError>,
}

async fn websocket_session(
    mut socket: WebSocket,
    state: ApiState,
    context: RequestContext,
    token: CancellationToken,
    _permit: OwnedSemaphorePermit,
) {
    let session_id = context.id().get();
    let mut session = SessionState {
        mode: None,
        pending_audio: None,
        transcriber: None,
        completed: false,
        failure: None,
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(MAX_WS_SESSION_SECONDS),
        websocket_loop(&mut socket, &state, &context, &mut session),
    )
    .await;
    let _ = token.cancel();
    let (close_code, close_reason) = if outcome.is_err() {
        let _ = send_error(&mut socket, session_id, "deadline_exceeded").await;
        (1008, "session deadline exceeded")
    } else if matches!(outcome, Ok(Err(()))) {
        match session.failure {
            Some(VoiceBackendError::Busy) => (1013, "voice capacity is busy"),
            Some(VoiceBackendError::DeadlineExceeded) => (1008, "session deadline exceeded"),
            Some(VoiceBackendError::Engine) => (1011, "voice engine failed"),
            _ => (1002, "protocol error"),
        }
    } else {
        (1000, "session closed")
    };
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: close_code,
            reason: close_reason.into(),
        })))
        .await;
}

async fn websocket_loop(
    socket: &mut WebSocket,
    state: &ApiState,
    context: &RequestContext,
    session: &mut SessionState,
) -> Result<(), ()> {
    while let Some(message) = socket.recv().await {
        let message = message.map_err(|_| ())?;
        match message {
            Message::Text(text) => {
                if session.pending_audio.is_some() {
                    send_error(socket, context.id().get(), "audio_frame_expected").await?;
                    return Err(());
                }
                let Ok(event) = serde_json::from_str::<ClientEvent>(&text) else {
                    send_error(socket, context.id().get(), "invalid_json").await?;
                    return Err(());
                };
                if handle_client_event(socket, state, context, session, event).await? {
                    return Ok(());
                }
            }
            Message::Binary(bytes) => {
                let Some(expected) = session.pending_audio.take() else {
                    send_error(socket, context.id().get(), "audio_declaration_required").await?;
                    return Err(());
                };
                if bytes.len() != expected || expected > MAX_WS_MESSAGE_BYTES {
                    send_error(socket, context.id().get(), "audio_frame_invalid").await?;
                    return Err(());
                }
                let Some(transcriber) = session.transcriber.as_mut() else {
                    send_error(socket, context.id().get(), "stt_session_required").await?;
                    return Err(());
                };
                let updates = match transcriber.push_pcm16(&bytes) {
                    Ok(updates) => updates,
                    Err(error) => {
                        return fail_backend(socket, session, context.id().get(), error).await;
                    }
                };
                for update in updates {
                    send_transcript(socket, context.id().get(), &update).await?;
                }
            }
            Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.map_err(|_| ())?,
            Message::Pong(_) => {}
            Message::Close(_) => return Ok(()),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn handle_client_event(
    socket: &mut WebSocket,
    state: &ApiState,
    context: &RequestContext,
    session: &mut SessionState,
    event: ClientEvent,
) -> Result<bool, ()> {
    let session_id = context.id().get();
    match event {
        ClientEvent::SessionStart { mode, sample_rate } if session.mode.is_none() => {
            session.mode = Some(mode);
            if mode == SessionMode::Stt {
                let Some(rate) = sample_rate else {
                    send_error(socket, session_id, "sample_rate_required").await?;
                    return Err(());
                };
                match state.backend.start_transcription(rate, context.clone()) {
                    Ok(transcriber) => session.transcriber = Some(transcriber),
                    Err(error) => return fail_backend(socket, session, session_id, error).await,
                }
            } else if sample_rate.is_some() {
                send_error(socket, session_id, "sample_rate_not_allowed").await?;
                return Err(());
            }
            send_event(
                socket,
                "session_ready",
                session_id,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        }
        ClientEvent::AudioAppend { bytes }
            if session.mode == Some(SessionMode::Stt)
                && !session.completed
                && bytes > 0
                && bytes <= MAX_WS_MESSAGE_BYTES =>
        {
            session.pending_audio = Some(bytes);
        }
        ClientEvent::AudioCommit
            if session.mode == Some(SessionMode::Stt) && !session.completed =>
        {
            let Some(transcriber) = session.transcriber.take() else {
                send_error(socket, session_id, "invalid_sequence").await?;
                return Err(());
            };
            let update = match transcriber.finish() {
                Ok(update) => update,
                Err(error) => return fail_backend(socket, session, session_id, error).await,
            };
            send_transcript(socket, session_id, &update).await?;
            session.completed = true;
            send_event(
                socket,
                "session_completed",
                session_id,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        }
        ClientEvent::SpeechGenerate { input, speed }
            if session.mode == Some(SessionMode::Tts) && !session.completed =>
        {
            let backend = Arc::clone(&state.backend);
            let worker_context = context.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                backend.synthesize(&input, speed, &worker_context)
            });
            let synthesis = loop {
                tokio::select! {
                    result = &mut worker => {
                        match result.unwrap_or(Err(VoiceBackendError::Engine)) {
                            Ok(synthesis) => break synthesis,
                            Err(error) => {
                                return fail_backend(socket, session, session_id, error).await;
                            }
                        }
                    }
                    incoming = socket.recv() => {
                        match incoming {
                            Some(Ok(Message::Text(text))) => {
                                let Ok(command) = serde_json::from_str::<ClientEvent>(&text) else {
                                    let _ = context.cancellation().cancel();
                                    worker.abort();
                                    send_error(socket, session_id, "invalid_json").await?;
                                    return Err(());
                                };
                                match command {
                                    ClientEvent::Cancel => {
                                        let _ = context.cancellation().cancel();
                                        worker.abort();
                                        send_event(socket, "cancelled", session_id, None, None, None, None, None).await?;
                                        return Ok(true);
                                    }
                                    ClientEvent::Close => {
                                        let _ = context.cancellation().cancel();
                                        worker.abort();
                                        return Ok(true);
                                    }
                                    ClientEvent::Ping => {
                                        send_event(socket, "pong", session_id, None, None, None, None, None).await?;
                                    }
                                    _ => {
                                        let _ = context.cancellation().cancel();
                                        worker.abort();
                                        send_error(socket, session_id, "invalid_sequence").await?;
                                        return Err(());
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(bytes))) => {
                                socket.send(Message::Pong(bytes)).await.map_err(|_| ())?;
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(Message::Close(_)) | Err(_)) | None => {
                                let _ = context.cancellation().cancel();
                                worker.abort();
                                return Ok(true);
                            }
                            Some(Ok(Message::Binary(_))) => {
                                let _ = context.cancellation().cancel();
                                worker.abort();
                                send_error(socket, session_id, "invalid_sequence").await?;
                                return Err(());
                            }
                        }
                    }
                }
            };
            if context.cancellation().is_cancelled() {
                return Ok(true);
            }
            send_event(
                socket,
                "speech_metadata",
                session_id,
                None,
                None,
                Some(synthesis.audio().sample_rate()),
                Some(1),
                Some("post_synthesis_transport"),
            )
            .await?;
            let pcm = synthesis.pcm16();
            for chunk in pcm.chunks(TTS_CHUNK_BYTES) {
                socket
                    .send(Message::Binary(Bytes::copy_from_slice(chunk)))
                    .await
                    .map_err(|_| ())?;
            }
            session.completed = true;
            send_event(
                socket,
                "speech_completed",
                session_id,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        }
        ClientEvent::Cancel => {
            let _ = context.cancellation().cancel();
            send_event(
                socket,
                "cancelled",
                session_id,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
            return Ok(true);
        }
        ClientEvent::Ping => {
            send_event(socket, "pong", session_id, None, None, None, None, None).await?;
        }
        ClientEvent::Close => return Ok(true),
        _ => {
            send_error(socket, session_id, "invalid_sequence").await?;
            return Err(());
        }
    }
    Ok(false)
}

/// Reports a backend failure as a stable `error` event before the session closes.
async fn fail_backend<T>(
    socket: &mut WebSocket,
    session: &mut SessionState,
    session_id: u64,
    error: VoiceBackendError,
) -> Result<T, ()> {
    session.failure = Some(error);
    send_error(socket, session_id, ApiError::from(error).code).await?;
    Err(())
}

async fn send_transcript(
    socket: &mut WebSocket,
    session_id: u64,
    update: &Transcript,
) -> Result<(), ()> {
    let kind = match update.kind {
        TranscriptKind::Interim => "transcript_interim",
        TranscriptKind::Final => "transcript_final",
    };
    send_event(
        socket,
        kind,
        session_id,
        Some(&update.text),
        None,
        None,
        None,
        None,
    )
    .await
}

async fn send_error(socket: &mut WebSocket, session_id: u64, code: &'static str) -> Result<(), ()> {
    send_event(
        socket,
        "error",
        session_id,
        None,
        Some(code),
        None,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_event(
    socket: &mut WebSocket,
    kind: &'static str,
    session_id: u64,
    text: Option<&str>,
    code: Option<&'static str>,
    sample_rate: Option<u32>,
    channels: Option<u8>,
    chunking: Option<&'static str>,
) -> Result<(), ()> {
    let payload = serde_json::to_string(&ServerEvent {
        kind,
        session_id,
        text,
        code,
        sample_rate,
        channels,
        chunking,
    })
    .map_err(|_| ())?;
    socket
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}

impl fmt::Debug for dyn VoiceBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VoiceBackend")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, sync::Arc, time::Duration};

    use axum::http::StatusCode;
    use futures_util::{SinkExt, StreamExt};
    use impossible_server_core::{CancellationToken, ServerLimits};
    use impossible_voice_audio::MonoPcm;
    use impossible_voice_stt::{Transcript, TranscriptKind};
    use impossible_voice_tts::Synthesis;
    use reqwest::Client;
    use serde_json::Value;
    use tokio::{net::TcpListener, task::JoinHandle};
    use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};

    use super::{RealtimeTranscriber, VoiceBackend, VoiceBackendError};
    use crate::{TemplateServer, VoiceEngineWorkload};

    struct FakeBackend;

    impl VoiceBackend for FakeBackend {
        fn transcribe(
            &self,
            _audio: &MonoPcm,
            _context: &impossible_server_core::RequestContext,
        ) -> Result<String, VoiceBackendError> {
            Ok("fake transcript".to_owned())
        }

        fn transcribe_timed(
            &self,
            _audio: &MonoPcm,
            _context: &impossible_server_core::RequestContext,
        ) -> Result<impossible_voice_stt::TimedTranscript, VoiceBackendError> {
            let word = |text: &str, start_seconds, end_seconds| impossible_voice_stt::Word {
                text: text.to_owned(),
                start_seconds,
                end_seconds,
            };
            Ok(impossible_voice_stt::TimedTranscript {
                text: "fake transcript again".to_owned(),
                duration_seconds: 4.0,
                words: vec![
                    word("fake", 0.25, 0.5),
                    word("transcript", 0.5, 1.0),
                    word("again", 2.5, 3.0),
                ],
            })
        }

        fn synthesize(
            &self,
            text: &str,
            _speed: f32,
            context: &impossible_server_core::RequestContext,
        ) -> Result<Synthesis, VoiceBackendError> {
            if text == "wait-for-cancel" {
                while !context.cancellation().is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(VoiceBackendError::Cancelled);
            }
            if text == "engine-failure" {
                return Err(VoiceBackendError::Engine);
            }
            let audio = MonoPcm::new(22_050, vec![0.0, 0.25, -0.25, 0.0])
                .map_err(|_| VoiceBackendError::Engine)?;
            Synthesis::from_audio(audio, 2).map_err(|_| VoiceBackendError::Engine)
        }

        fn start_transcription(
            &self,
            sample_rate: u32,
            _context: impossible_server_core::RequestContext,
        ) -> Result<Box<dyn RealtimeTranscriber>, VoiceBackendError> {
            // 8 kHz stands in for an STT engine whose sessions are all occupied.
            if sample_rate == 8_000 {
                return Err(VoiceBackendError::Busy);
            }
            Ok(Box::new(FakeTranscriber { bytes: 0 }))
        }
    }

    struct FakeTranscriber {
        bytes: usize,
    }

    impl RealtimeTranscriber for FakeTranscriber {
        fn push_pcm16(&mut self, bytes: &[u8]) -> Result<Vec<Transcript>, VoiceBackendError> {
            self.bytes += bytes.len();
            Ok(vec![Transcript {
                kind: TranscriptKind::Interim,
                text: format!("partial-{}", self.bytes),
            }])
        }

        fn finish(self: Box<Self>) -> Result<Transcript, VoiceBackendError> {
            Ok(Transcript {
                kind: TranscriptKind::Final,
                text: format!("final-{}", self.bytes),
            })
        }
    }

    async fn start_server()
    -> Result<(String, CancellationToken, JoinHandle<std::io::Result<()>>), Box<dyn Error>> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let server = TemplateServer::with_limits(
            VoiceEngineWorkload::with_backend(Arc::new(FakeBackend)),
            ServerLimits::default(),
        );
        let server_shutdown = shutdown.clone();
        let task = tokio::spawn(async move { server.serve(listener, server_shutdown).await });
        Ok((format!("127.0.0.1:{}", address.port()), shutdown, task))
    }

    async fn stop_server(
        shutdown: CancellationToken,
        task: JoinHandle<std::io::Result<()>>,
    ) -> Result<(), Box<dyn Error>> {
        let _ = shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), task).await???;
        Ok(())
    }

    #[tokio::test]
    async fn real_http_network_contract_supports_pcm_wav_and_errors() -> Result<(), Box<dyn Error>>
    {
        let (address, shutdown, task) = start_server().await?;
        let client = Client::new();
        let pcm = vec![0_u8; 640];
        let transcription = client
            .post(format!("http://{address}/api/v1/transcriptions"))
            .header("content-type", "audio/pcm")
            .header("x-audio-sample-rate", "16000")
            .body(pcm)
            .send()
            .await?;
        assert_eq!(transcription.status(), StatusCode::OK);
        let transcription: Value = serde_json::from_slice(&transcription.bytes().await?)?;
        assert_eq!(transcription["text"], "fake transcript");

        let speech = client
            .post(format!("http://{address}/v1/audio/speech"))
            .header("content-type", "application/json")
            .body(r#"{"input":"hello","voice":"kristin","response_format":"wav"}"#)
            .send()
            .await?;
        assert_eq!(speech.status(), StatusCode::OK);
        assert_eq!(speech.headers()["content-type"], "audio/wav");
        assert_eq!(&speech.bytes().await?[..4], b"RIFF");

        let invalid = client
            .post(format!("http://{address}/api/v1/transcriptions"))
            .header("content-type", "audio/mpeg")
            .body(vec![0_u8; 4])
            .send()
            .await?;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let malformed = client
            .post(format!("http://{address}/v1/audio/speech"))
            .header("content-type", "application/json")
            .body("{")
            .send()
            .await?;
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        assert!(malformed.headers().contains_key("x-request-id"));
        let malformed: Value = serde_json::from_slice(&malformed.bytes().await?)?;
        assert_eq!(malformed["error"]["code"], "invalid_request");
        stop_server(shutdown, task).await
    }

    fn wav_16k(samples: usize) -> Vec<u8> {
        let data_len = u32::try_from(samples * 2).unwrap_or(u32::MAX);
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&32_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(wav.len() + samples * 2, 0);
        wav
    }

    /// One multipart part: name, optional part content type, and value.
    type Part<'a> = (&'a str, Option<&'a str>, &'a [u8]);

    async fn post_form(
        client: &Client,
        address: &str,
        parts: &[Part<'_>],
    ) -> Result<reqwest::Response, Box<dyn Error>> {
        const BOUNDARY: &str = "impossible-voice-test-boundary";
        let mut body = Vec::new();
        for (name, content_type, value) in parts {
            body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
            if *name == "file" {
                body.extend_from_slice(
                    format!(
                        "content-disposition: form-data; name=\"{name}\"; filename=\"a.wav\"\r\n"
                    )
                    .as_bytes(),
                );
            } else {
                body.extend_from_slice(
                    format!("content-disposition: form-data; name=\"{name}\"\r\n").as_bytes(),
                );
            }
            if let Some(content_type) = content_type {
                body.extend_from_slice(format!("content-type: {content_type}\r\n").as_bytes());
            }
            body.extend_from_slice(b"\r\n");
            body.extend_from_slice(value);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        Ok(client
            .post(format!("http://{address}/v1/audio/transcriptions"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .send()
            .await?)
    }

    #[tokio::test]
    async fn openai_transcription_accepts_common_client_fields() -> Result<(), Box<dyn Error>> {
        let (address, shutdown, task) = start_server().await?;
        let client = Client::new();
        let wav = wav_16k(320);

        // The shape OpenAI SDKs send: a generic file type plus model, language and options.
        let json = post_form(
            &client,
            &address,
            &[
                ("file", Some("application/octet-stream"), &wav),
                ("model", None, b"whisper-1"),
                ("language", None, b"en"),
                ("temperature", None, b"0"),
                ("prompt", None, b"Names: Maria."),
                ("response_format", None, b"json"),
            ],
        )
        .await?;
        assert_eq!(json.status(), StatusCode::OK);
        let json: Value = serde_json::from_slice(&json.bytes().await?)?;
        assert_eq!(json["text"], "fake transcript");

        // A file part with no type at all, asking for plain text.
        let text = post_form(
            &client,
            &address,
            &[("file", None, &wav), ("response_format", None, b"text")],
        )
        .await?;
        assert_eq!(text.status(), StatusCode::OK);
        assert_eq!(text.headers()["content-type"], "text/plain; charset=utf-8");
        assert_eq!(text.text().await?, "fake transcript");

        for (parts, message) in [
            (
                vec![
                    ("file", None, wav.as_slice()),
                    ("language", None, b"fr".as_slice()),
                ],
                "language is unsupported; the curated model is English-only",
            ),
            (
                vec![
                    ("file", None, wav.as_slice()),
                    ("response_format", None, b"mp4".as_slice()),
                ],
                "response_format must be json, text, verbose_json, srt, or vtt",
            ),
            (
                vec![
                    ("file", None, wav.as_slice()),
                    ("temperature", None, b"1.5".as_slice()),
                ],
                "temperature must be between 0 and 1",
            ),
            (
                vec![
                    ("file", None, wav.as_slice()),
                    ("response_format", None, b"json".as_slice()),
                    ("response_format", None, b"text".as_slice()),
                ],
                "multipart field is unsupported or duplicated",
            ),
            (
                vec![(
                    "file",
                    Some("application/octet-stream"),
                    [0_u8; 64].as_slice(),
                )],
                "audio content type is unsupported",
            ),
        ] {
            let rejected = post_form(&client, &address, &parts).await?;
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
            let rejected: Value = serde_json::from_slice(&rejected.bytes().await?)?;
            assert_eq!(rejected["error"]["message"], message);
        }
        stop_server(shutdown, task).await
    }

    #[tokio::test]
    async fn openai_transcription_returns_timestamps_and_subtitles() -> Result<(), Box<dyn Error>> {
        let (address, shutdown, task) = start_server().await?;
        let client = Client::new();
        let wav = wav_16k(320);

        let verbose = post_form(
            &client,
            &address,
            &[
                ("file", None, &wav),
                ("response_format", None, b"verbose_json"),
                ("timestamp_granularities[]", None, b"word"),
                ("timestamp_granularities[]", None, b"segment"),
            ],
        )
        .await?;
        assert_eq!(verbose.status(), StatusCode::OK);
        let verbose: Value = serde_json::from_slice(&verbose.bytes().await?)?;
        assert_eq!(verbose["text"], "fake transcript again");
        assert_eq!(verbose["duration"], 4.0);
        assert_eq!(verbose["segments"].as_array().map(Vec::len), Some(2));
        assert_eq!(verbose["segments"][0]["text"], "fake transcript");
        assert_eq!(verbose["segments"][1]["start"], 2.5);
        assert_eq!(verbose["words"][1]["word"], "transcript");
        assert_eq!(verbose["words"][1]["end"], 1.0);

        let segments_only = post_form(
            &client,
            &address,
            &[
                ("file", None, &wav),
                ("response_format", None, b"verbose_json"),
            ],
        )
        .await?;
        let segments_only: Value = serde_json::from_slice(&segments_only.bytes().await?)?;
        assert!(segments_only.get("words").is_none());

        let srt = post_form(
            &client,
            &address,
            &[("file", None, &wav), ("response_format", None, b"srt")],
        )
        .await?;
        assert_eq!(srt.status(), StatusCode::OK);
        assert_eq!(
            srt.text().await?,
            "1\n00:00:00,250 --> 00:00:01,000\nfake transcript\n\n\
             2\n00:00:02,500 --> 00:00:03,000\nagain\n\n"
        );

        let vtt = post_form(
            &client,
            &address,
            &[("file", None, &wav), ("response_format", None, b"vtt")],
        )
        .await?;
        assert_eq!(vtt.headers()["content-type"], "text/vtt; charset=utf-8");
        assert!(
            vtt.text()
                .await?
                .starts_with("WEBVTT\n\n00:00:00.250 --> 00:00:01.000\n")
        );

        let mismatched = post_form(
            &client,
            &address,
            &[
                ("file", None, &wav),
                ("timestamp_granularities[]", None, b"word"),
            ],
        )
        .await?;
        assert_eq!(mismatched.status(), StatusCode::BAD_REQUEST);
        let mismatched: Value = serde_json::from_slice(&mismatched.bytes().await?)?;
        assert_eq!(
            mismatched["error"]["message"],
            "timestamp_granularities requires response_format verbose_json"
        );
        stop_server(shutdown, task).await
    }

    #[tokio::test]
    async fn real_websocket_stt_enforces_sequence_and_emits_interim_final()
    -> Result<(), Box<dyn Error>> {
        let (address, shutdown, task) = start_server().await?;
        let (mut socket, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
        socket
            .send(ClientMessage::Text(
                r#"{"type":"session_start","mode":"stt","sample_rate":16000}"#.into(),
            ))
            .await?;
        assert!(next_text(&mut socket).await?.contains("session_ready"));
        socket
            .send(ClientMessage::Text(
                r#"{"type":"audio_append","bytes":4}"#.into(),
            ))
            .await?;
        socket
            .send(ClientMessage::Binary(vec![0_u8; 4].into()))
            .await?;
        assert!(next_text(&mut socket).await?.contains("transcript_interim"));
        socket
            .send(ClientMessage::Text(r#"{"type":"audio_commit"}"#.into()))
            .await?;
        assert!(next_text(&mut socket).await?.contains("transcript_final"));
        assert!(next_text(&mut socket).await?.contains("session_completed"));
        socket.close(None).await?;

        let (mut invalid, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
        invalid
            .send(ClientMessage::Binary(vec![0_u8; 2].into()))
            .await?;
        assert!(
            next_text(&mut invalid)
                .await?
                .contains("audio_declaration_required")
        );

        let (mut malformed, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
        malformed.send(ClientMessage::Text("{".into())).await?;
        assert!(next_text(&mut malformed).await?.contains("invalid_json"));
        let close = malformed.next().await.ok_or("missing protocol close")??;
        assert!(
            matches!(close, ClientMessage::Close(Some(frame)) if frame.code == tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Protocol)
        );
        stop_server(shutdown, task).await
    }

    #[tokio::test]
    async fn real_websocket_tts_labels_post_synthesis_chunks() -> Result<(), Box<dyn Error>> {
        let (address, shutdown, task) = start_server().await?;
        let (mut socket, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
        socket
            .send(ClientMessage::Text(
                r#"{"type":"session_start","mode":"tts","sample_rate":null}"#.into(),
            ))
            .await?;
        assert!(next_text(&mut socket).await?.contains("session_ready"));
        socket
            .send(ClientMessage::Text(
                r#"{"type":"speech_generate","input":"hello","speed":1.0}"#.into(),
            ))
            .await?;
        let metadata = next_text(&mut socket).await?;
        assert!(metadata.contains("post_synthesis_transport"));
        let audio = socket.next().await.ok_or("missing audio")??;
        assert!(matches!(audio, ClientMessage::Binary(bytes) if !bytes.is_empty()));
        assert!(next_text(&mut socket).await?.contains("speech_completed"));
        stop_server(shutdown, task).await
    }

    #[tokio::test]
    async fn realtime_tts_reads_cancel_while_native_work_is_running() -> Result<(), Box<dyn Error>>
    {
        let (address, shutdown, task) = start_server().await?;
        let (mut socket, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
        socket
            .send(ClientMessage::Text(
                r#"{"type":"session_start","mode":"tts","sample_rate":null}"#.into(),
            ))
            .await?;
        assert!(next_text(&mut socket).await?.contains("session_ready"));
        socket
            .send(ClientMessage::Text(
                r#"{"type":"speech_generate","input":"wait-for-cancel","speed":1.0}"#.into(),
            ))
            .await?;
        socket
            .send(ClientMessage::Text(r#"{"type":"cancel"}"#.into()))
            .await?;
        let cancelled =
            tokio::time::timeout(Duration::from_millis(500), next_text(&mut socket)).await??;
        assert!(cancelled.contains("cancelled"));
        stop_server(shutdown, task).await
    }

    #[tokio::test]
    async fn realtime_backend_failures_emit_error_events_and_close_codes()
    -> Result<(), Box<dyn Error>> {
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        let (address, shutdown, task) = start_server().await?;
        let cases = [
            (
                r#"{"type":"session_start","mode":"stt"}"#,
                None,
                "sample_rate_required",
                CloseCode::Protocol,
            ),
            (
                r#"{"type":"session_start","mode":"stt","sample_rate":8000}"#,
                None,
                "overloaded",
                CloseCode::Again,
            ),
            (
                r#"{"type":"session_start","mode":"tts","sample_rate":null}"#,
                Some(r#"{"type":"speech_generate","input":"engine-failure"}"#),
                "engine_error",
                CloseCode::Error,
            ),
        ];
        for (start, follow_up, code, close_code) in cases {
            let (mut socket, _) = connect_async(format!("ws://{address}/api/v1/realtime")).await?;
            socket.send(ClientMessage::Text(start.into())).await?;
            if let Some(follow_up) = follow_up {
                assert!(next_text(&mut socket).await?.contains("session_ready"));
                socket.send(ClientMessage::Text(follow_up.into())).await?;
            }
            let error: Value = serde_json::from_str(&next_text(&mut socket).await?)?;
            assert_eq!(error["type"], "error");
            assert_eq!(error["code"], code);
            let close = socket.next().await.ok_or("missing close")??;
            assert!(
                matches!(&close, ClientMessage::Close(Some(frame)) if frame.code == close_code),
                "unexpected close for {code}: {close:?}"
            );
        }
        stop_server(shutdown, task).await
    }

    async fn next_text<S>(
        socket: &mut tokio_tungstenite::WebSocketStream<S>,
    ) -> Result<String, Box<dyn Error>>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            match socket.next().await.ok_or("socket closed")?? {
                ClientMessage::Text(text) => return Ok(text.to_string()),
                ClientMessage::Ping(bytes) => socket.send(ClientMessage::Pong(bytes)).await?,
                _ => {}
            }
        }
    }
}
