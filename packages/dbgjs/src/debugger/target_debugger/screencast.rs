use super::*;
use crate::api::service_api::{
    ScreencastFormat, ScreencastFrameMetadata, ScreencastInput, ScreencastKeyEventType,
    ScreencastKeyInput, ScreencastMessage, ScreencastMouseButton, ScreencastMouseEventType, ScreencastMouseInput,
    ScreencastOptions, ScreencastSize, ScreencastSummary, ScreencastViewport,
};
use linkrpc::prelude::{JsonRpcError, error_codes};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use crate::debugger::cdp_runtime::{RawCdpEvent, RawCdpTarget};
use tokio::sync::Notify;

/// Clicks, wheel, and key events that may wait for the page; mouse moves are coalesced.
const INPUT_QUEUE: usize = 256;
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_FRAME_KICK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME_WINDOW: u8 = 5;

/// What a screencast needs from a page: its CDP session's ID, raw requests, and raw events.
#[async_trait::async_trait]
pub trait ScreencastTarget: Clone + Send + Sync + 'static {
    fn session_id(&self) -> &str;
    fn subscribe_raw_events(&self) -> broadcast::Receiver<RawCdpEvent>;
    async fn raw_cdp_request(&self, method: String, params: Value) -> Result<Value, JsonRpcError>;
}

#[async_trait::async_trait]
impl ScreencastTarget for TargetDebuggerHandle {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn subscribe_raw_events(&self) -> broadcast::Receiver<RawCdpEvent> {
        self.raw_events.subscribe()
    }

    async fn raw_cdp_request(&self, method: String, params: Value) -> Result<Value, JsonRpcError> {
        TargetDebuggerHandle::raw_cdp_request(self, method, params).await
    }
}

#[async_trait::async_trait]
impl ScreencastTarget for RawCdpTarget {
    fn session_id(&self) -> &str {
        RawCdpTarget::session_id(self)
    }

    fn subscribe_raw_events(&self) -> broadcast::Receiver<RawCdpEvent> {
        RawCdpTarget::subscribe_raw_events(self)
    }

    async fn raw_cdp_request(&self, method: String, params: Value) -> Result<Value, JsonRpcError> {
        RawCdpTarget::raw_cdp_request(self, &method, params).await
    }
}

impl TargetDebuggerHandle {
    /// See [`screencast`].
    pub async fn screencast(
        &self,
        options: ScreencastOptions,
        input: mpsc::Receiver<ScreencastInput>,
        output: mpsc::Sender<ScreencastMessage>,
    ) -> Result<ScreencastSummary, JsonRpcError> {
        screencast(self, options, input, output).await
    }
}

/// Runs one screencast of this target until `input` ends (`Ok`) or the target fails (`Err`).
/// Frames go to `output`. Up to `options.window` frames may await the client's ack; the
/// browser renders the next frame only after the service acks the previous one, which it
/// does as soon as that frame can be sent, so at most one newer frame waits in the service.
/// Pointer and key input is dispatched in order on a separate task, so a blocking input
/// dispatch (e.g. a native context menu) does not stall frames. Chromium answers input for
/// hidden pages (e.g. minimized windows) only after seconds, so moves waiting for dispatch
/// collapse into the latest one.
pub async fn screencast<T: ScreencastTarget>(
    target: &T,
    options: ScreencastOptions,
    mut input: mpsc::Receiver<ScreencastInput>,
    output: mpsc::Sender<ScreencastMessage>,
) -> Result<ScreencastSummary, JsonRpcError> {
    let window = usize::from(options.window.unwrap_or(1));
    if !(1..=usize::from(MAX_FRAME_WINDOW)).contains(&window) {
        return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, "window must be in 1..=5"));
    }
    let mut events = target.subscribe_raw_events();
    target.raw_cdp_request("Page.enable".into(), json!({})).await?;
    // Without interception, an HTML5 drag starts the OS drag loop, which never sees CDP input.
    // Browsers that cannot intercept still screencast; their drags just do not reach the page.
    let _ = target.raw_cdp_request("Input.setInterceptDrags".into(), json!({ "enabled": true })).await;
    start_screencast(target, &options, options.size).await?;
    let kick = target.clone();
    let first_frame_kick = tokio::spawn(async move {
        // Forces a compositor frame so an idle page still produces its first screencast frame.
        let _ = tokio::time::timeout(
            FIRST_FRAME_KICK_TIMEOUT,
            kick.raw_cdp_request("Page.captureScreenshot".into(), json!({ "format": "jpeg", "quality": 1 })),
        ).await;
    });
    let pending_input = Arc::new(InputQueue::default());
    // Set whenever the page zoom may have changed; the dispatcher then re-reads it before the next mouse event.
    let zoom_stale = Arc::new(AtomicBool::new(true));
    let drag = DragSlot::default();
    let mut dispatcher = tokio::spawn(dispatch_input(target.clone(), pending_input.clone(), zoom_stale.clone(), drag.clone()));
    let mut frames = 0u64;
    // Frames sent to the client and not yet acked by it.
    let mut in_flight: Vec<u64> = Vec::with_capacity(window);
    // A frame the window had no room for; the browser waits for its ack.
    let mut held: Option<ScreencastMessage> = None;
    let mut viewport_overridden = false;
    let result = loop {
        tokio::select! {
            biased;
            failure = &mut dispatcher => break Err(match failure {
                Ok(Err(error)) => error,
                Ok(Ok(())) => internal_error("screencast input dispatcher stopped"),
                Err(error) => internal_error(&format!("screencast input dispatcher failed: {error}")),
            }),
            message = input.recv() => match message {
                None => break Ok(()),
                Some(ScreencastInput::FrameAck { frame_id }) => {
                    let Some(position) = in_flight.iter().position(|id| *id == frame_id) else {
                        continue;
                    };
                    in_flight.remove(position);
                    if let Some(frame) = held.take() {
                        match forward_frame(target, frame, &mut in_flight, &output).await {
                            Ok(true) => frames += 1,
                            Ok(false) => break Ok(()),
                            Err(error) => break Err(error),
                        }
                    }
                }
                Some(ScreencastInput::Resize(size)) => {
                    in_flight.clear();
                    held = None;
                    if let Err(error) = target.raw_cdp_request("Page.stopScreencast".into(), json!({})).await {
                        break Err(error);
                    }
                    if let Err(error) = start_screencast(target, &options, Some(size)).await {
                        break Err(error);
                    }
                }
                Some(ScreencastInput::Viewport(viewport)) => {
                    if let Err(error) = override_viewport(target, viewport).await {
                        break Err(error);
                    }
                    viewport_overridden = true;
                    zoom_stale.store(true, Ordering::SeqCst);
                }
                Some(ScreencastInput::ResetViewport) => {
                    if viewport_overridden {
                        if let Err(error) = target.raw_cdp_request("Emulation.clearDeviceMetricsOverride".into(), json!({})).await {
                            break Err(error);
                        }
                        viewport_overridden = false;
                        zoom_stale.store(true, Ordering::SeqCst);
                    }
                }
                Some(command) => {
                    if !pending_input.push(command) {
                        break Err(invalid_state(
                            "screencast input queue overflow; clicks and keys are arriving faster than the page handles them (hidden pages handle input slowly)",
                        ));
                    }
                }
            },
            event = events.recv() => match event {
                Ok(event) if event.session.session_id != target.session_id() => {}
                Ok(event) => match event.method.as_str() {
                    "Page.screencastFrame" => {
                        let frame = match parse_frame(&options, &event.params) {
                            Ok(frame) => frame,
                            Err(error) => break Err(error),
                        };
                        // A zoom change repaints, so every zoom change is followed by a frame.
                        zoom_stale.store(true, Ordering::SeqCst);
                        if in_flight.len() >= window {
                            held = Some(frame);
                            continue;
                        }
                        match forward_frame(target, frame, &mut in_flight, &output).await {
                            Ok(true) => frames += 1,
                            Ok(false) => break Ok(()),
                            Err(error) => break Err(error),
                        }
                    }
                    "Page.screencastVisibilityChanged" => {
                        let visible = event.params.get("visible").and_then(Value::as_bool).unwrap_or(true);
                        if output.send(ScreencastMessage::Visibility { visible }).await.is_err() {
                            break Ok(());
                        }
                    }
                    "Input.dragIntercepted" => {
                        let data = event.params.get("data").cloned().unwrap_or(Value::Null);
                        *drag.lock().unwrap() = Some(InterceptedDrag { data, entered: false });
                    }
                    "Inspector.detached" => {
                        break Err(JsonRpcError::new(error_codes::PEER_DISCONNECTED, "target detached during screencast"));
                    }
                    _ => {}
                },
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    break Err(invalid_state(&format!("screencast lost {count} target events; restart the screencast")));
                }
                Err(broadcast::error::RecvError::Closed) => {
                    break Err(JsonRpcError::new(error_codes::PEER_DISCONNECTED, "target debugger stopped during screencast"));
                }
            },
        }
    };
    dispatcher.abort();
    first_frame_kick.abort();
    let unfinished_drag = drag.lock().unwrap().take();
    if let Some(drag) = unfinished_drag {
        let _ = tokio::time::timeout(
            STOP_TIMEOUT,
            target.raw_cdp_request("Input.dispatchDragEvent".into(), drag_event("dragCancel", 0.0, 0.0, &drag.data, 0)),
        ).await;
    }
    let _ = tokio::time::timeout(
        STOP_TIMEOUT,
        target.raw_cdp_request("Input.setInterceptDrags".into(), json!({ "enabled": false })),
    ).await;
    if viewport_overridden {
        let _ = tokio::time::timeout(
            STOP_TIMEOUT,
            target.raw_cdp_request("Emulation.clearDeviceMetricsOverride".into(), json!({})),
        ).await;
    }
    let _ = tokio::time::timeout(
        STOP_TIMEOUT,
        target.raw_cdp_request("Page.stopScreencast".into(), json!({})),
    ).await;
    result.map(|()| ScreencastSummary { frames })
}

/// Sends `frame` to the client and acks it to the browser, which then renders the next one.
/// Returns `false` once the client is gone.
async fn forward_frame<T: ScreencastTarget>(
    target: &T,
    frame: ScreencastMessage,
    in_flight: &mut Vec<u64>,
    output: &mpsc::Sender<ScreencastMessage>,
) -> Result<bool, JsonRpcError> {
    let ScreencastMessage::Frame { frame_id, .. } = &frame else {
        return Err(internal_error("only frames are forwarded through the frame window"));
    };
    let frame_id = *frame_id;
    if output.send(frame).await.is_err() {
        return Ok(false);
    }
    in_flight.push(frame_id);
    target.raw_cdp_request("Page.screencastFrameAck".into(), json!({ "sessionId": frame_id })).await?;
    Ok(true)
}

async fn start_screencast<T: ScreencastTarget>(
    target: &T,
    options: &ScreencastOptions,
    size: Option<ScreencastSize>,
) -> Result<(), JsonRpcError> {
    let mut params = json!({
        "format": match options.format {
            ScreencastFormat::Jpeg => "jpeg",
            ScreencastFormat::Png => "png",
        },
        "everyNthFrame": 1,
    });
    if let Some(quality) = options.quality {
        if quality > 100 {
            return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, "quality must be in 0..=100"));
        }
        params["quality"] = json!(quality);
    }
    if let Some(size) = size {
        if size.max_width == 0 || size.max_height == 0 {
            return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, "screencast size must be positive"));
        }
        params["maxWidth"] = json!(size.max_width);
        params["maxHeight"] = json!(size.max_height);
    }
    target.raw_cdp_request("Page.startScreencast".into(), params).await.map(drop)
}

async fn override_viewport<T: ScreencastTarget>(target: &T, viewport: ScreencastViewport) -> Result<(), JsonRpcError> {
    if viewport.width == 0 || viewport.height == 0 || viewport.width > 16_384 || viewport.height > 16_384 {
        return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, "viewport size must be in 1..=16384"));
    }
    if !(viewport.device_scale_factor > 0.0 && viewport.device_scale_factor <= 8.0) {
        return Err(JsonRpcError::new(error_codes::INVALID_PARAMS, "viewport deviceScaleFactor must be in (0, 8]"));
    }
    target.raw_cdp_request("Emulation.setDeviceMetricsOverride".into(), json!({
        "width": viewport.width,
        "height": viewport.height,
        "deviceScaleFactor": viewport.device_scale_factor,
        "mobile": false,
    })).await.map(drop)
}

/// Mouse and key input waiting for the dispatcher, in order. A mouse move replaces a move queued
/// directly before it with the same buttons and modifiers, so a slow page receives the latest
/// pointer position instead of a growing backlog.
#[derive(Default)]
struct InputQueue {
    queue: Mutex<VecDeque<ScreencastInput>>,
    queued: Notify,
}

impl InputQueue {
    /// Returns `false` when [`INPUT_QUEUE`] events that cannot be coalesced are already waiting.
    fn push(&self, input: ScreencastInput) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if let (ScreencastInput::Mouse(next), Some(ScreencastInput::Mouse(last))) = (&input, queue.back_mut()) {
            if is_move(last) && is_move(next) && last.buttons == next.buttons && last.modifiers == next.modifiers {
                *last = next.clone();
                return true;
            }
        }
        if queue.len() >= INPUT_QUEUE {
            return false;
        }
        queue.push_back(input);
        drop(queue);
        self.queued.notify_one();
        true
    }

    async fn pop(&self) -> ScreencastInput {
        loop {
            if let Some(input) = self.queue.lock().unwrap().pop_front() {
                return input;
            }
            self.queued.notified().await;
        }
    }
}

fn is_move(mouse: &ScreencastMouseInput) -> bool {
    mouse.event_type == ScreencastMouseEventType::MouseMoved
}

/// An HTML5 drag the browser handed over (`Input.dragIntercepted`) instead of starting the OS drag
/// loop; pointer input continues it with `Input.dispatchDragEvent` until the button is released.
struct InterceptedDrag {
    data: Value,
    entered: bool,
}

type DragSlot = Arc<Mutex<Option<InterceptedDrag>>>;

/// The drag events that continue an intercepted drag with `mouse`, and whether `mouse` itself
/// still goes to the page: moves only drag; a release drops and then releases the button.
fn continue_drag(slot: &DragSlot, mouse: &ScreencastMouseInput) -> (Vec<Value>, bool) {
    let mut slot = slot.lock().unwrap();
    let Some(drag) = slot.as_mut() else {
        return (Vec::new(), true);
    };
    let release = match mouse.event_type {
        ScreencastMouseEventType::MouseMoved => false,
        ScreencastMouseEventType::MouseReleased => true,
        ScreencastMouseEventType::MousePressed | ScreencastMouseEventType::MouseWheel => return (Vec::new(), true),
    };
    let mut kinds = Vec::new();
    if !std::mem::replace(&mut drag.entered, true) {
        kinds.push("dragEnter");
    }
    kinds.push("dragOver");
    if release {
        kinds.push("drop");
    }
    let events = kinds.into_iter()
        .map(|kind| drag_event(kind, mouse.x, mouse.y, &drag.data, mouse.modifiers))
        .collect();
    if release {
        *slot = None;
    }
    (events, release)
}

fn drag_event(kind: &str, x: f64, y: f64, data: &Value, modifiers: u32) -> Value {
    json!({ "type": kind, "x": x, "y": y, "data": data, "modifiers": modifiers })
}

/// The button a move reports while `buttons` (CDP bits: left 1, right 2, middle 4) are held.
/// Chromium starts HTML5 drags only from moves that name the pressed button.
fn held_button(buttons: u32) -> ScreencastMouseButton {
    if buttons & 1 != 0 {
        ScreencastMouseButton::Left
    } else if buttons & 4 != 0 {
        ScreencastMouseButton::Middle
    } else if buttons & 2 != 0 {
        ScreencastMouseButton::Right
    } else {
        ScreencastMouseButton::None
    }
}

/// Dispatches queued input until the screencast aborts it; ends only when a dispatch fails.
async fn dispatch_input<T: ScreencastTarget>(
    target: T,
    queue: Arc<InputQueue>,
    zoom_stale: Arc<AtomicBool>,
    drag: DragSlot,
) -> Result<(), JsonRpcError> {
    let mut zoom = 1.0;
    loop {
        let (method, params) = match queue.pop().await {
            ScreencastInput::Mouse(mut mouse) => {
                if zoom_stale.swap(false, Ordering::SeqCst) {
                    zoom = page_zoom(&target).await?;
                }
                // Frame coordinates are device-independent pixels; Input.dispatchMouseEvent takes CSS pixels.
                mouse.x = to_css_pixels(mouse.x, zoom);
                mouse.y = to_css_pixels(mouse.y, zoom);
                if is_move(&mouse) && mouse.button == ScreencastMouseButton::None {
                    mouse.button = held_button(mouse.buttons);
                }
                let (drag_events, forward) = continue_drag(&drag, &mouse);
                for event in drag_events {
                    target.raw_cdp_request("Input.dispatchDragEvent".into(), event).await?;
                }
                if !forward {
                    continue;
                }
                ("Input.dispatchMouseEvent", serde_json::to_value(mouse))
            }
            ScreencastInput::Key(key) => {
                if key.key == "Escape" && key.event_type != ScreencastKeyEventType::KeyUp {
                    let cancelled = drag.lock().unwrap().take();
                    if let Some(cancelled) = cancelled {
                        target.raw_cdp_request(
                            "Input.dispatchDragEvent".into(),
                            drag_event("dragCancel", 0.0, 0.0, &cancelled.data, key.modifiers),
                        ).await?;
                    }
                }
                let commands = editing_commands(&key, cfg!(target_os = "macos"));
                let params = serde_json::to_value(key).map(|mut params| {
                    if let Some(commands) = commands {
                        params["commands"] = json!(commands);
                    }
                    params
                });
                ("Input.dispatchKeyEvent", params)
            }
            ScreencastInput::InsertText { text } => ("Input.insertText", Ok(json!({ "text": text }))),
            ScreencastInput::FrameAck { .. }
            | ScreencastInput::Resize(_)
            | ScreencastInput::Viewport(_)
            | ScreencastInput::ResetViewport => continue,
        };
        let params = strip_nulls(params.map_err(|error| internal_error(&error.to_string()))?);
        target.raw_cdp_request(method.into(), params).await?;
    }
}

/// The page's CSS-to-device-independent pixel ratio (e.g. 1.2 for a page zoomed to 120%).
async fn page_zoom<T: ScreencastTarget>(target: &T) -> Result<f64, JsonRpcError> {
    let metrics = target.raw_cdp_request("Page.getLayoutMetrics".into(), json!({})).await?;
    // Chromium before 92 omits `zoom`; such pages were never zoomed for input purposes.
    Ok(metrics.pointer("/cssVisualViewport/zoom")
        .and_then(Value::as_f64)
        .filter(|zoom| zoom.is_finite() && *zoom > 0.0)
        .unwrap_or(1.0))
}

/// Rounded to 1/1000 px: Chromium reports zoom as a float32 (1.2 is 1.2000000477), so 960 / zoom
/// would be 799.99997, which the page's integer `clientX` truncates to 799.
fn to_css_pixels(frame_pixels: f64, zoom: f64) -> f64 {
    (frame_pixels / zoom * 1000.0).round() / 1000.0
}

/// On macOS the native menu, not the page, turns Cmd shortcuts into editing commands, and
/// injected key events never reach that menu; CDP runs the command when the event names it.
fn editing_commands(key: &ScreencastKeyInput, mac: bool) -> Option<&'static [&'static str]> {
    const META: u32 = 4;
    const SHIFT: u32 = 8;
    let down = matches!(key.event_type, ScreencastKeyEventType::KeyDown | ScreencastKeyEventType::RawKeyDown);
    if !mac || !down || key.modifiers & META == 0 {
        return None;
    }
    let shift = key.modifiers & SHIFT != 0;
    Some(match (key.code.as_str(), shift) {
        ("KeyA", false) => &["selectAll"],
        ("KeyC", false) => &["copy"],
        ("KeyX", false) => &["cut"],
        ("KeyV", false) => &["paste"],
        ("KeyZ", false) => &["undo"],
        ("KeyZ", true) => &["redo"],
        _ => return None,
    })
}

/// CDP rejects explicit `null` for optional input fields.
fn strip_nulls(mut value: Value) -> Value {
    if let Value::Object(map) = &mut value {
        map.retain(|_, value| !value.is_null());
    }
    value
}

fn parse_frame(options: &ScreencastOptions, params: &Value) -> Result<ScreencastMessage, JsonRpcError> {
    let malformed = |field: &str| invalid_state(&format!("malformed Page.screencastFrame: missing {field}"));
    let frame_id = params.get("sessionId").and_then(Value::as_u64).ok_or_else(|| malformed("sessionId"))?;
    let data_base64 = params.get("data").and_then(Value::as_str).ok_or_else(|| malformed("data"))?.to_owned();
    let metadata: ScreencastFrameMetadata = serde_json::from_value(
        params.get("metadata").cloned().ok_or_else(|| malformed("metadata"))?,
    ).map_err(|error| invalid_state(&format!("malformed Page.screencastFrame metadata: {error}")))?;
    Ok(ScreencastMessage::Frame {
        frame_id,
        media_type: match options.format {
            ScreencastFormat::Jpeg => "image/jpeg",
            ScreencastFormat::Png => "image/png",
        }.to_owned(),
        data_base64,
        metadata,
    })
}

fn invalid_state(message: &str) -> JsonRpcError {
    JsonRpcError::new(error_codes::INVALID_REQUEST, message)
}

fn internal_error(message: &str) -> JsonRpcError {
    JsonRpcError::new(error_codes::INTERNAL_ERROR, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::service_api::{
        ScreencastKeyEventType, ScreencastKeyInput, ScreencastMouseButton, ScreencastMouseEventType,
        ScreencastMouseInput, TargetDebuggerPhase,
    };
    use crate::debugger::cdp_runtime::RawCdpEvent;
    use crate::debugger::debugger_engine::SessionKey;
    use linkrpc::connection::channel::{Channel, RejectingHandler};
    use linkrpc::prelude::{JsonRpcMessage, MessageTransport};
    use linkrpc::protocol::jsonrpc::{JsonRpcRequest, JsonRpcResponse, ResponsePayload};
    use linkrpc::transport::memory::transport_pair_of;

    struct FakeBrowser<T: MessageTransport> {
        transport: T,
    }

    impl<T: MessageTransport> FakeBrowser<T> {
        /// Receives the next CDP request and answers it with `{}`.
        async fn answer(&self) -> (String, Value) {
            self.answer_with(json!({})).await
        }

        /// Receives the next CDP request and answers it with `result`.
        async fn answer_with(&self, result: Value) -> (String, Value) {
            let JsonRpcMessage::Request(JsonRpcRequest { id, method, params }) =
                tokio::time::timeout(Duration::from_secs(2), self.transport.recv())
                    .await
                    .expect("expected a CDP request")
                    .unwrap()
            else {
                panic!("expected a CDP request");
            };
            self.transport.send(JsonRpcMessage::Response(JsonRpcResponse {
                id: Some(id),
                payload: ResponsePayload::Result(result),
            })).await.unwrap();
            (method, params.unwrap_or(Value::Null))
        }

        /// Answers the screencast's setup: Page.enable, drag interception, start, and the first-frame kick.
        async fn answer_setup(&self) {
            for _ in 0..4 {
                self.answer().await;
            }
        }

        /// Answers the screencast's teardown requests up to `Page.stopScreencast` and returns their methods.
        async fn answer_teardown(&self) -> Vec<String> {
            let mut methods = Vec::new();
            loop {
                let method = self.answer().await.0;
                methods.push(method.clone());
                if method == "Page.stopScreencast" {
                    return methods;
                }
            }
        }
    }

    fn event(session_id: &str, method: &str, params: Value) -> RawCdpEvent {
        RawCdpEvent {
            session: SessionKey { connection_generation: 1, session_id: session_id.into() },
            method: method.into(),
            params,
        }
    }

    fn frame_event(session_id: &str, frame_id: u64) -> RawCdpEvent {
        event(session_id, "Page.screencastFrame", json!({
            "sessionId": frame_id,
            "data": "AAAA",
            "metadata": {
                "offsetTop": 0, "pageScaleFactor": 1, "deviceWidth": 800, "deviceHeight": 600,
                "scrollOffsetX": 0, "scrollOffsetY": 0, "timestamp": 1.5,
            },
        }))
    }

    #[tokio::test]
    async fn screencast_forwards_own_frames_acks_them_dispatches_input_and_stops() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, mut frames) = mpsc::channel(8);
        let options = ScreencastOptions {
            format: ScreencastFormat::Jpeg,
            quality: Some(70),
            size: Some(ScreencastSize { max_width: 800, max_height: 600 }),
            window: None,
        };
        let run = tokio::spawn({
            let handle = handle.clone();
            async move { handle.screencast(options, input_receiver, output).await }
        });

        assert_eq!(browser.answer().await, ("Page.enable".into(), json!({})));
        assert_eq!(browser.answer().await, ("Input.setInterceptDrags".into(), json!({ "enabled": true })));
        assert_eq!(browser.answer().await, ("Page.startScreencast".into(), json!({
            "format": "jpeg", "everyNthFrame": 1, "quality": 70, "maxWidth": 800, "maxHeight": 600,
        })));
        assert_eq!(browser.answer().await.0, "Page.captureScreenshot");

        raw_events.send(frame_event("child-session", 6)).unwrap();
        raw_events.send(frame_event("native-session", 7)).unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv()).await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(&frame).unwrap(), json!({
            "kind": "frame", "frameId": 7, "mediaType": "image/jpeg", "dataBase64": "AAAA",
            "metadata": {
                "offsetTop": 0.0, "pageScaleFactor": 1.0, "deviceWidth": 800.0, "deviceHeight": 600.0,
                "scrollOffsetX": 0.0, "scrollOffsetY": 0.0, "timestamp": 1.5,
            },
        }));

        input.send(ScreencastInput::FrameAck { frame_id: 6 }).await.unwrap();
        input.send(ScreencastInput::FrameAck { frame_id: 7 }).await.unwrap();
        assert_eq!(browser.answer().await, ("Page.screencastFrameAck".into(), json!({ "sessionId": 7 })));

        input.send(ScreencastInput::Mouse(ScreencastMouseInput {
            event_type: ScreencastMouseEventType::MousePressed,
            x: 10.0, y: 20.0,
            button: ScreencastMouseButton::Left,
            buttons: 1, click_count: 1, delta_x: 0.0, delta_y: 0.0, modifiers: 0,
        })).await.unwrap();
        assert_eq!(browser.answer().await.0, "Page.getLayoutMetrics");
        assert_eq!(browser.answer().await, ("Input.dispatchMouseEvent".into(), json!({
            "type": "mousePressed", "x": 10.0, "y": 20.0, "button": "left", "buttons": 1,
            "clickCount": 1, "deltaX": 0.0, "deltaY": 0.0, "modifiers": 0,
        })));
        input.send(ScreencastInput::Key(ScreencastKeyInput {
            event_type: ScreencastKeyEventType::KeyDown,
            key: "a".into(), code: "KeyA".into(), text: Some("a".into()),
            windows_virtual_key_code: Some(65), auto_repeat: false, modifiers: 0,
        })).await.unwrap();
        assert_eq!(browser.answer().await, ("Input.dispatchKeyEvent".into(), json!({
            "type": "keyDown", "key": "a", "code": "KeyA", "text": "a",
            "windowsVirtualKeyCode": 65, "autoRepeat": false, "modifiers": 0,
        })));

        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        assert_eq!(run.await.unwrap().unwrap(), ScreencastSummary { frames: 1 });
        channel_task.abort();
    }

    #[tokio::test]
    async fn screencast_removes_its_viewport_override_when_the_stream_ends() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events;
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, _frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Jpeg, quality: None, size: None, window: None },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        input.send(ScreencastInput::Viewport(ScreencastViewport { width: 800, height: 600, device_scale_factor: 1.5 })).await.unwrap();
        assert_eq!(browser.answer().await, ("Emulation.setDeviceMetricsOverride".into(), json!({
            "width": 800, "height": 600, "deviceScaleFactor": 1.5, "mobile": false,
        })));
        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Emulation.clearDeviceMetricsOverride", "Page.stopScreencast"]);
        assert_eq!(run.await.unwrap().unwrap(), ScreencastSummary { frames: 0 });
        channel_task.abort();
    }

    #[tokio::test]
    async fn screencast_keeps_up_to_window_frames_in_flight_and_holds_one_more() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, mut frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Jpeg, quality: None, size: None, window: Some(2) },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        async fn next_frame_id(frames: &mut mpsc::Receiver<ScreencastMessage>) -> u64 {
            match tokio::time::timeout(Duration::from_secs(2), frames.recv()).await.unwrap().unwrap() {
                ScreencastMessage::Frame { frame_id, .. } => frame_id,
                other => panic!("expected a frame, got {other:?}"),
            }
        }
        let browser_ack = |(method, params): (String, Value)| {
            assert_eq!(method, "Page.screencastFrameAck");
            params["sessionId"].as_u64().unwrap()
        };

        // Two frames fit the window: each is forwarded and acked to the browser at once.
        raw_events.send(frame_event("native-session", 1)).unwrap();
        assert_eq!(browser_ack(browser.answer().await), 1);
        raw_events.send(frame_event("native-session", 2)).unwrap();
        assert_eq!(browser_ack(browser.answer().await), 2);
        assert_eq!(next_frame_id(&mut frames).await, 1);
        assert_eq!(next_frame_id(&mut frames).await, 2);

        // The third waits, neither forwarded nor acked, until the client returns credit.
        raw_events.send(frame_event("native-session", 3)).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(200), browser.transport.recv()).await.is_err());
        assert!(frames.try_recv().is_err());
        input.send(ScreencastInput::FrameAck { frame_id: 99 }).await.unwrap();
        input.send(ScreencastInput::FrameAck { frame_id: 1 }).await.unwrap();
        assert_eq!(browser_ack(browser.answer().await), 3);
        assert_eq!(next_frame_id(&mut frames).await, 3);

        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        assert_eq!(run.await.unwrap().unwrap(), ScreencastSummary { frames: 3 });
        channel_task.abort();
    }

    #[tokio::test]
    async fn screencast_rejects_windows_outside_one_to_five() {
        let handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        for window in [0, 6] {
            let (_input, input_receiver) = mpsc::channel(1);
            let (output, _frames) = mpsc::channel(1);
            let error = handle.screencast(
                ScreencastOptions { format: ScreencastFormat::Jpeg, quality: None, size: None, window: Some(window) },
                input_receiver,
                output,
            ).await.unwrap_err();
            assert_eq!((error.code, error.message.as_str()), (error_codes::INVALID_PARAMS, "window must be in 1..=5"));
        }
    }

    #[test]
    fn mac_cmd_shortcuts_name_their_editing_command() {
        let key = |event_type, code: &str, modifiers| ScreencastKeyInput {
            event_type,
            key: code.trim_start_matches("Key").to_lowercase(),
            code: code.into(),
            text: None,
            windows_virtual_key_code: None,
            auto_repeat: false,
            modifiers,
        };
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::RawKeyDown, "KeyZ", 4), true), Some(&["undo"][..]));
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::RawKeyDown, "KeyZ", 12), true), Some(&["redo"][..]));
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::RawKeyDown, "KeyA", 4), true), Some(&["selectAll"][..]));
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::KeyUp, "KeyZ", 4), true), None);
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::RawKeyDown, "KeyZ", 2), true), None, "Ctrl is not Cmd");
        assert_eq!(editing_commands(&key(ScreencastKeyEventType::RawKeyDown, "KeyZ", 4), false), None, "only macOS needs commands");
    }

    #[tokio::test]
    async fn screencast_converts_mouse_input_to_css_pixels_of_a_zoomed_page() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, mut frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Jpeg, quality: None, size: None, window: None },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        let mouse_move = |x, y| ScreencastInput::Mouse(ScreencastMouseInput {
            event_type: ScreencastMouseEventType::MouseMoved,
            x, y,
            button: ScreencastMouseButton::None,
            buttons: 0, click_count: 0, delta_x: 0.0, delta_y: 0.0, modifiers: 0,
        });
        let dispatched_at = |(method, params): (String, Value)| {
            assert_eq!(method, "Input.dispatchMouseEvent");
            (params["x"].as_f64().unwrap(), params["y"].as_f64().unwrap())
        };

        // A page zoomed to 120% (reported as float32): frame (960, 600) is CSS (800, 500).
        input.send(mouse_move(960.0, 600.0)).await.unwrap();
        assert_eq!(
            browser.answer_with(json!({ "cssVisualViewport": { "zoom": 1.2000000476837158 } })).await.0,
            "Page.getLayoutMetrics",
        );
        assert_eq!(dispatched_at(browser.answer().await), (800.0, 500.0));

        // The zoom is cached until the next frame.
        input.send(mouse_move(120.0, 60.0)).await.unwrap();
        assert_eq!(dispatched_at(browser.answer().await), (100.0, 50.0));

        // A frame may follow a zoom change, so the zoom is read again.
        raw_events.send(frame_event("native-session", 1)).unwrap();
        assert_eq!(browser.answer().await.0, "Page.screencastFrameAck");
        tokio::time::timeout(Duration::from_secs(2), frames.recv()).await.unwrap().unwrap();
        input.send(mouse_move(480.0, 360.0)).await.unwrap();
        assert_eq!(
            browser.answer_with(json!({ "cssVisualViewport": { "zoom": 1.0 } })).await.0,
            "Page.getLayoutMetrics",
        );
        assert_eq!(dispatched_at(browser.answer().await), (480.0, 360.0));

        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        run.await.unwrap().unwrap();
        channel_task.abort();
    }

    #[tokio::test]
    async fn screencast_coalesces_moves_while_a_slow_page_handles_input() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, _frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Png, quality: None, size: None, window: None },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        let mouse = |event_type, x, buttons| ScreencastInput::Mouse(ScreencastMouseInput {
            event_type,
            x, y: 1.0,
            button: if event_type == ScreencastMouseEventType::MouseMoved { ScreencastMouseButton::None } else { ScreencastMouseButton::Left },
            buttons, click_count: 1, delta_x: 0.0, delta_y: 0.0, modifiers: 0,
        });
        let dispatched = |(method, params): (String, Value)| {
            assert_eq!(method, "Input.dispatchMouseEvent");
            (params["type"].as_str().unwrap().to_owned(), params["x"].as_f64().unwrap(), params["buttons"].as_u64().unwrap())
        };

        input.send(mouse(ScreencastMouseEventType::MouseMoved, 1.0, 0)).await.unwrap();
        assert_eq!(browser.answer().await.0, "Page.getLayoutMetrics");
        // The page has not answered the first move yet; far more input than INPUT_QUEUE arrives.
        for x in 2..=300 {
            input.send(mouse(ScreencastMouseEventType::MouseMoved, f64::from(x), 0)).await.unwrap();
        }
        input.send(mouse(ScreencastMouseEventType::MousePressed, 300.0, 1)).await.unwrap();
        for x in 301..=310 {
            input.send(mouse(ScreencastMouseEventType::MouseMoved, f64::from(x), 1)).await.unwrap();
        }
        input.send(mouse(ScreencastMouseEventType::MouseReleased, 310.0, 0)).await.unwrap();
        input.send(mouse(ScreencastMouseEventType::MouseMoved, 311.0, 0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let mut received = Vec::new();
        for _ in 0..6 {
            received.push(dispatched(browser.answer().await));
        }
        assert_eq!(received, [
            ("mouseMoved".to_owned(), 1.0, 0),
            ("mouseMoved".to_owned(), 300.0, 0),
            ("mousePressed".to_owned(), 300.0, 1),
            ("mouseMoved".to_owned(), 310.0, 1),
            ("mouseReleased".to_owned(), 310.0, 0),
            ("mouseMoved".to_owned(), 311.0, 0),
        ]);

        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        run.await.unwrap().unwrap();
        channel_task.abort();
    }

    #[tokio::test]
    async fn screencast_continues_intercepted_drags_with_drag_events() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (input, input_receiver) = mpsc::channel(8);
        let (output, _frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Png, quality: None, size: None, window: None },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        let mouse = |event_type, x, buttons| ScreencastInput::Mouse(ScreencastMouseInput {
            event_type,
            x, y: 5.0,
            button: if event_type == ScreencastMouseEventType::MouseMoved { ScreencastMouseButton::None } else { ScreencastMouseButton::Left },
            buttons, click_count: 1, delta_x: 0.0, delta_y: 0.0, modifiers: 0,
        });
        let summary = |(method, params): (String, Value)| (method, params["type"].as_str().unwrap().to_owned(), params["x"].as_f64().unwrap());
        let data = json!({ "items": [], "dragOperationsMask": 1 });
        let intercept = || {
            raw_events.send(event("native-session", "Input.dragIntercepted", json!({ "data": data }))).unwrap();
        };

        input.send(mouse(ScreencastMouseEventType::MousePressed, 10.0, 1)).await.unwrap();
        assert_eq!(browser.answer().await.0, "Page.getLayoutMetrics");
        browser.answer().await;
        // A move with a held button names it; Chromium starts HTML5 drags only from such moves.
        input.send(mouse(ScreencastMouseEventType::MouseMoved, 20.0, 1)).await.unwrap();
        let (method, params) = browser.answer().await;
        assert_eq!((method.as_str(), params["button"].as_str()), ("Input.dispatchMouseEvent", Some("left")));

        intercept();
        tokio::time::sleep(Duration::from_millis(50)).await;
        input.send(mouse(ScreencastMouseEventType::MouseMoved, 30.0, 1)).await.unwrap();
        input.send(mouse(ScreencastMouseEventType::MouseReleased, 40.0, 0)).await.unwrap();
        let mut received = Vec::new();
        for _ in 0..5 {
            received.push(summary(browser.answer().await));
        }
        assert_eq!(received, [
            ("Input.dispatchDragEvent".to_owned(), "dragEnter".to_owned(), 30.0),
            ("Input.dispatchDragEvent".to_owned(), "dragOver".to_owned(), 30.0),
            ("Input.dispatchDragEvent".to_owned(), "dragOver".to_owned(), 40.0),
            ("Input.dispatchDragEvent".to_owned(), "drop".to_owned(), 40.0),
            ("Input.dispatchMouseEvent".to_owned(), "mouseReleased".to_owned(), 40.0),
        ]);

        // Escape cancels a drag, then still reaches the page.
        intercept();
        tokio::time::sleep(Duration::from_millis(50)).await;
        input.send(ScreencastInput::Key(ScreencastKeyInput {
            event_type: ScreencastKeyEventType::RawKeyDown,
            key: "Escape".into(), code: "Escape".into(), text: None,
            windows_virtual_key_code: Some(27), auto_repeat: false, modifiers: 0,
        })).await.unwrap();
        let (method, params) = browser.answer().await;
        assert_eq!((method.as_str(), params["type"].as_str(), &params["data"]), ("Input.dispatchDragEvent", Some("dragCancel"), &data));
        assert_eq!(browser.answer().await.0, "Input.dispatchKeyEvent");

        drop(input);
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        run.await.unwrap().unwrap();
        channel_task.abort();
    }

    #[test]
    fn input_queue_bounds_clicks_and_keys_but_not_moves() {
        let key = || ScreencastInput::Key(ScreencastKeyInput {
            event_type: ScreencastKeyEventType::Char,
            key: "a".into(), code: "KeyA".into(), text: Some("a".into()),
            windows_virtual_key_code: None, auto_repeat: false, modifiers: 0,
        });
        let mouse_move = |x| ScreencastInput::Mouse(ScreencastMouseInput {
            event_type: ScreencastMouseEventType::MouseMoved,
            x, y: 0.0,
            button: ScreencastMouseButton::None,
            buttons: 0, click_count: 0, delta_x: 0.0, delta_y: 0.0, modifiers: 0,
        });
        let queue = InputQueue::default();
        for _ in 0..INPUT_QUEUE - 1 {
            assert!(queue.push(key()));
        }
        assert!(queue.push(mouse_move(1.0)), "the last free place takes a move");
        assert!(queue.push(mouse_move(2.0)), "a full queue still coalesces moves");
        assert!(!queue.push(key()), "a full queue rejects keys");
        assert_eq!(queue.queue.lock().unwrap().back(), Some(&mouse_move(2.0)));
    }

    #[tokio::test]
    async fn screencast_fails_explicitly_when_the_target_detaches() {
        let (transport, browser) = transport_pair_of();
        let browser = FakeBrowser { transport: browser };
        let channel = Channel::new(Box::new(transport), Box::new(RejectingHandler));
        let channel_task = tokio::spawn({
            let channel = channel.clone();
            async move { channel.run().await }
        });
        let mut handle = TargetDebuggerHandle::stub_for_tests(
            super::super::tests::target_snapshot(TargetDebuggerPhase::Running),
        );
        let (raw_events, _) = broadcast::channel(16);
        handle.raw_events = raw_events.clone();
        handle.raw_cdp_channel = Some(channel);
        let (commands, _command_receiver) = mpsc::channel(1);
        handle.commands = commands;

        let (_input, input_receiver) = mpsc::channel(8);
        let (output, _frames) = mpsc::channel(8);
        let run = tokio::spawn({
            let handle = handle.clone();
            async move {
                handle.screencast(
                    ScreencastOptions { format: ScreencastFormat::Png, quality: None, size: None, window: None },
                    input_receiver,
                    output,
                ).await
            }
        });
        browser.answer_setup().await;
        raw_events.send(event("native-session", "Inspector.detached", json!({ "reason": "target_closed" }))).unwrap();
        assert_eq!(browser.answer_teardown().await, ["Input.setInterceptDrags", "Page.stopScreencast"]);
        let error = run.await.unwrap().unwrap_err();
        assert_eq!((error.code, error.message.as_str()), (error_codes::PEER_DISCONNECTED, "target detached during screencast"));
        channel_task.abort();
    }
}
