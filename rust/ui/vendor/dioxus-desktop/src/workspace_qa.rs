//! Fixed, instance-local controls for the Workspace lab WebView on Windows.

use crate::DesktopService;
use futures_channel::oneshot;
use serde_json::{json, Value};
use std::io;
use tao::platform::windows::WindowExtWindows;
use webview2_com::{CallDevToolsProtocolMethodCompletedHandler, CoTaskMemPWSTR};
use wry::WebViewExtWindows;

/// A fixed operation on the isolated Workspace QA document.
pub enum WorkspaceQaInput {
    /// Enter one digit in the dedicated QA field.
    Edit(u8),
    /// Toggle the lab panel.
    Panel,
    /// Scroll the lab viewport in one of its permitted directions.
    Scroll {
        /// Move back toward the top when set.
        back: bool,
    },
    /// Activate the lab's Stop control.
    Stop,
}

/// The bounds of the visible QA marker in WebView CSS pixels.
pub struct WorkspaceQaBounds {
    /// Left edge.
    pub left: f64,
    /// Top edge.
    pub top: f64,
    /// Right edge.
    pub right: f64,
    /// Bottom edge.
    pub bottom: f64,
}

impl WorkspaceQaBounds {
    fn center(&self) -> (f64, f64) {
        (
            (self.left + self.right) / 2.0,
            (self.top + self.bottom) / 2.0,
        )
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unconfirmed Workspace QA WebView operation",
    )
}

fn css_bounds(response: &Value) -> io::Result<WorkspaceQaBounds> {
    let quad = response["model"]["content"]
        .as_array()
        .ok_or_else(invalid)?;
    let numbers = quad
        .iter()
        .map(Value::as_f64)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    let [left, top, right, top_again, right_again, bottom, left_again, bottom_again] =
        numbers.as_slice()
    else {
        return Err(invalid());
    };
    if [left, top, right, bottom]
        .iter()
        .any(|&value| !(0.0..=4096.0).contains(value))
        || left >= right
        || top >= bottom
        || left != left_again
        || right != right_again
        || top != top_again
        || bottom != bottom_again
    {
        return Err(invalid());
    }
    Ok(WorkspaceQaBounds {
        left: *left,
        top: *top,
        right: *right,
        bottom: *bottom,
    })
}

impl DesktopService {
    async fn workspace_qa_protocol(
        &self,
        method: &'static str,
        arguments: Value,
    ) -> io::Result<Value> {
        let parameters = arguments.to_string();
        let method = CoTaskMemPWSTR::from(method);
        let parameters = CoTaskMemPWSTR::from(parameters.as_str());
        let (sender, receiver) = oneshot::channel();
        let result =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, result| {
                let _ = sender.send(status.map(|()| result));
                Ok(())
            }));
        // The WebView owns this controller on the STA. The parameters live
        // through the COM call. Completion yields back to the event loop.
        unsafe {
            self.webview.controller().CoreWebView2().and_then(|core| {
                core.CallDevToolsProtocolMethod(
                    *method.as_ref().as_pcwstr(),
                    *parameters.as_ref().as_pcwstr(),
                    &result,
                )
            })
        }
        .map_err(io::Error::other)?;
        let reply = receiver
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        if reply.len() > 16 * 1024 {
            return Err(invalid());
        }
        Ok(serde_json::from_str(&reply)?)
    }

    async fn workspace_qa_node(&self, selector: &'static str) -> io::Result<u64> {
        let response = self
            .workspace_qa_protocol("DOM.getDocument", json!({"depth":0}))
            .await?;
        let root = response["root"]["nodeId"]
            .as_u64()
            .filter(|node| *node > 0)
            .ok_or_else(invalid)?;
        let response = self
            .workspace_qa_protocol(
                "DOM.querySelector",
                json!({"nodeId":root,"selector":selector}),
            )
            .await?;
        response["nodeId"]
            .as_u64()
            .filter(|node| *node > 0)
            .ok_or_else(invalid)
    }

    async fn workspace_qa_box(&self, selector: &'static str) -> io::Result<WorkspaceQaBounds> {
        let node = self.workspace_qa_node(selector).await?;
        let response = self
            .workspace_qa_protocol("DOM.getBoxModel", json!({"nodeId":node}))
            .await?;
        css_bounds(&response)
    }

    /// Dispatch a fixed QA action to this WebView instance without a debugger port.
    pub async fn workspace_qa_input(
        &self,
        action: WorkspaceQaInput,
        before_input: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if let WorkspaceQaInput::Edit(digit) = action {
            if digit > 9 {
                return Err(invalid());
            }
            let field = self.workspace_qa_node("#mt013-qa-edit").await?;
            self.workspace_qa_protocol("DOM.focus", json!({"nodeId":field}))
                .await?;
            before_input()?;
            self.workspace_qa_protocol("Input.insertText", json!({"text":digit.to_string()}))
                .await?;
            return Ok(());
        }
        let selector = match action {
            WorkspaceQaInput::Panel => "#mt013-qa-panel",
            WorkspaceQaInput::Scroll { .. } => "#mt013-qa-scroll",
            WorkspaceQaInput::Stop => "#mt013-qa-stop",
            WorkspaceQaInput::Edit(_) => return Err(invalid()),
        };
        let (x, y) = self.workspace_qa_box(selector).await?.center();
        before_input()?;
        if let WorkspaceQaInput::Scroll { back } = action {
            let delta_y = if back { -96 } else { 96 };
            self.workspace_qa_protocol(
                "Input.dispatchMouseEvent",
                json!({
                    "type":"mouseWheel", "x":x, "y":y, "deltaX":0, "deltaY":delta_y
                }),
            )
            .await?;
        } else {
            for event in ["mousePressed", "mouseReleased"] {
                self.workspace_qa_protocol(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type":event, "x":x, "y":y, "button":"left", "clickCount":1
                    }),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Return the window handle for verifying the marker in this process.
    pub fn workspace_qa_window(&self) -> usize {
        self.window.hwnd() as usize
    }

    /// Read the mounted QA marker rectangle, without reading the rest of the document.
    pub async fn workspace_qa_marker_bounds(&self) -> io::Result<WorkspaceQaBounds> {
        self.workspace_qa_box("#mt013-qa-marker").await
    }

    /// Confirm the Stop control exists in this QA document without activating it.
    pub async fn workspace_qa_stop_ready(&self) -> io::Result<()> {
        self.workspace_qa_box("#mt013-qa-stop").await.map(|_| ())
    }

    /// Check the actual DOM's event-specific marker attribute.
    pub async fn workspace_qa_marker_value(&self) -> io::Result<String> {
        let node = self.workspace_qa_node("#mt013-qa-marker").await?;
        let response = self
            .workspace_qa_protocol("DOM.getAttributes", json!({"nodeId":node}))
            .await?;
        let fields = response["attributes"].as_array().ok_or_else(invalid)?;
        if !fields.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let mut marker = fields
            .chunks_exact(2)
            .filter(|field| field[0] == "data-mt013-marker");
        let value = marker
            .next()
            .and_then(|field| field[1].as_str())
            .ok_or_else(invalid)?;
        if value.len() != 16
            || !value
                .bytes()
                .all(|byte| matches!(byte,b'0'..=b'9' | b'a'..=b'f'))
            || marker.next().is_some()
        {
            return Err(invalid());
        }
        Ok(value.to_owned())
    }
}
