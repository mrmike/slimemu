use serde::{Deserialize, Serialize};

/// Image encoding requested for guest screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    pub fn mime_type(&self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
}

/// Guest UI input event sent to `slim-agentd` / `SlimUiBridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    Tap {
        x: i32,
        y: i32,
    },
    LongPress {
        x: i32,
        y: i32,
        duration_ms: u32,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    },
    TypeText {
        text: String,
    },
    PressKey {
        keycode: i32,
    },
}

/// Compact structured Accessibility / Compose Semantics node returned by `SlimUiBridge`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// Jetpack Compose `Modifier.testTag(...)` mapped from resource/extra semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_tag: Option<String>,
    /// Screen bounds `[left, top, right, bottom]` in pixels.
    #[serde(default)]
    pub bounds: [i32; 4],
    #[serde(default)]
    pub clickable: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub scrollable: bool,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<UiNode>,
}

fn default_true() -> bool {
    true
}

impl UiNode {
    /// Center point `(x, y)` of this node's bounding box.
    pub fn center(&self) -> (i32, i32) {
        (
            (self.bounds[0] + self.bounds[2]) / 2,
            (self.bounds[1] + self.bounds[3]) / 2,
        )
    }

    /// Recursively search this node and its descendants for the first match of `selector`.
    pub fn find_first(&self, selector: &ElementSelector) -> Option<&UiNode> {
        if selector.matches(self) {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find_first(selector) {
                return Some(found);
            }
        }
        None
    }

    /// Recursively search this node and its descendants for the first visible match of `selector`.
    ///
    /// Always recurses into `self.children` even when `!self.visible` so invisible
    /// layout wrappers (or synthetic roots built with `UiNode::default()`) do not hide
    /// visible child controls.
    pub fn find_first_visible(&self, selector: &ElementSelector) -> Option<&UiNode> {
        if self.visible && selector.matches(self) {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find_first_visible(selector) {
                return Some(found);
            }
        }
        None
    }

    /// Returns `true` if this node is visible and represents an interactive UI control
    /// (clickable, scrollable, focused, or an enabled interactive input/toggle widget).
    pub fn is_interactive(&self) -> bool {
        if !self.visible {
            return false;
        }
        self.clickable
            || self.scrollable
            || self.focused
            || (self.enabled
                && self
                    .class_name
                    .as_deref()
                    .is_some_and(is_interactive_widget_class))
    }

    /// Prune non-interactive nodes from a UI tree, hoisting interactive descendants past
    /// non-interactive layout wrappers.
    ///
    /// For clickable (non-scrollable) containers without direct `text` or `content_desc`,
    /// visible labels from non-interactive descendants are hoisted onto the container so
    /// button labels remain intact after child pruning.
    pub fn filter_interactive(nodes: Vec<UiNode>) -> Vec<UiNode> {
        let mut out = Vec::new();
        for node in nodes {
            filter_interactive_into(node, &mut out);
        }
        out
    }
}

fn filter_interactive_into(mut node: UiNode, out: &mut Vec<UiNode>) {
    if !node.is_interactive() {
        for child in node.children {
            filter_interactive_into(child, out);
        }
        return;
    }

    if node.clickable && !node.scrollable {
        let has_text = node.text.as_deref().is_some_and(|s| !s.trim().is_empty());
        if !has_text {
            let mut texts = Vec::new();
            collect_non_interactive_texts(&node.children, &mut texts);
            if !texts.is_empty() {
                node.text = Some(texts.join(" "));
            }
        }

        let has_label = node.text.as_deref().is_some_and(|s| !s.trim().is_empty())
            || node
                .content_desc
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if !has_label {
            let mut descs = Vec::new();
            collect_non_interactive_content_descs(&node.children, &mut descs);
            if !descs.is_empty() {
                node.content_desc = Some(descs.join(" "));
            }
        }
    }

    let mut filtered_children = Vec::new();
    for child in node.children {
        filter_interactive_into(child, &mut filtered_children);
    }
    node.children = filtered_children;
    out.push(node);
}

fn normalize_ui_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn collect_non_interactive_texts(children: &[UiNode], out: &mut Vec<String>) {
    for child in children {
        if child.is_interactive() {
            continue;
        }
        if child.visible {
            if let Some(text) = child
                .text
                .as_deref()
                .map(normalize_ui_text)
                .filter(|s| !s.is_empty())
            {
                out.push(text);
            }
        }
        collect_non_interactive_texts(&child.children, out);
    }
}

fn collect_non_interactive_content_descs(children: &[UiNode], out: &mut Vec<String>) {
    for child in children {
        if child.is_interactive() {
            continue;
        }
        if child.visible {
            if let Some(desc) = child
                .content_desc
                .as_deref()
                .map(normalize_ui_text)
                .filter(|s| !s.is_empty())
            {
                out.push(desc);
            }
        }
        collect_non_interactive_content_descs(&child.children, out);
    }
}

fn candidate_text_labels(node: &UiNode) -> Vec<String> {
    let mut labels = Vec::new();
    let mut has_direct_text = false;
    let mut has_direct_desc = false;

    if let Some(raw) = node.text.as_deref() {
        let norm = normalize_ui_text(raw);
        if !norm.is_empty() {
            has_direct_text = true;
            labels.push(norm);
        }
    }
    if let Some(raw) = node.content_desc.as_deref() {
        let norm = normalize_ui_text(raw);
        if !norm.is_empty() {
            has_direct_desc = true;
            if !labels.iter().any(|l| l == &norm) {
                labels.push(norm);
            }
        }
    }

    if node.clickable && !node.scrollable {
        if !has_direct_text {
            let mut texts = Vec::new();
            collect_non_interactive_texts(&node.children, &mut texts);
            if !texts.is_empty() {
                let joined = texts.join(" ");
                if !labels.iter().any(|l| l == &joined) {
                    labels.push(joined);
                }
            }
        }
        if !has_direct_desc {
            let mut descs = Vec::new();
            collect_non_interactive_content_descs(&node.children, &mut descs);
            if !descs.is_empty() {
                let joined = descs.join(" ");
                if !labels.iter().any(|l| l == &joined) {
                    labels.push(joined);
                }
            }
        }
    }

    labels
}

fn candidate_content_descs(node: &UiNode) -> Vec<String> {
    let mut descs = Vec::new();
    if let Some(raw) = node.content_desc.as_deref() {
        let norm = normalize_ui_text(raw);
        if !norm.is_empty() {
            descs.push(norm);
            return descs;
        }
    }
    if node.clickable && !node.scrollable {
        let mut child_descs = Vec::new();
        collect_non_interactive_content_descs(&node.children, &mut child_descs);
        if !child_descs.is_empty() {
            descs.push(child_descs.join(" "));
        }
    }
    descs
}

fn is_interactive_widget_class(class_name: &str) -> bool {
    let simple = class_name.rsplit('.').next().unwrap_or(class_name);
    matches!(
        simple,
        "EditText"
            | "AutoCompleteTextView"
            | "MultiAutoCompleteTextView"
            | "CheckBox"
            | "Switch"
            | "SwitchCompat"
            | "MaterialSwitch"
            | "RadioButton"
            | "ToggleButton"
            | "SeekBar"
            | "Spinner"
            | "Slider"
    )
}

/// Selector criteria used by `wait_for_element` (all specified fields must match).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
}

impl ElementSelector {
    pub fn matches(&self, node: &UiNode) -> bool {
        if self.text.is_some() || self.text_contains.is_some() {
            let labels = candidate_text_labels(node);
            if let Some(t) = &self.text {
                let target = normalize_ui_text(t);
                if target.is_empty() {
                    let exact_empty = node
                        .text
                        .as_deref()
                        .is_some_and(|raw| normalize_ui_text(raw).is_empty());
                    if !exact_empty {
                        return false;
                    }
                } else if !labels.iter().any(|l| l == &target) {
                    return false;
                }
            }
            if let Some(sub) = &self.text_contains {
                let needle = normalize_ui_text(sub);
                if needle.is_empty() {
                    if labels.is_empty() && node.text.is_none() {
                        return false;
                    }
                } else if !labels.iter().any(|l| l.contains(&needle)) {
                    return false;
                }
            }
        }
        if let Some(rid) = &self.resource_id {
            if node.resource_id.as_deref() != Some(rid.as_str()) {
                return false;
            }
        }
        if let Some(cd) = &self.content_desc {
            let target = normalize_ui_text(cd);
            if target.is_empty() {
                let exact_empty = node
                    .content_desc
                    .as_deref()
                    .is_some_and(|raw| normalize_ui_text(raw).is_empty());
                if !exact_empty {
                    return false;
                }
            } else {
                let descs = candidate_content_descs(node);
                if !descs.iter().any(|d| d == &target) {
                    return false;
                }
            }
        }
        if let Some(tag) = &self.test_tag {
            if node.test_tag.as_deref() != Some(tag.as_str()) {
                return false;
            }
        }
        if let Some(cls) = &self.class_name {
            if node.class_name.as_deref() != Some(cls.as_str()) {
                return false;
            }
        }
        true
    }
}

/// RPC request sent from host to `slim-agentd` over `virtio-vsock` port 7000.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentRequest {
    Ping,
    SyncClock {
        host_utc_ns: i64,
    },
    ExecShell {
        command: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    PushFile {
        remote_path: String,
        data_base64: String,
        #[serde(default)]
        mode: Option<u32>,
        /// When `true`, append decoded bytes to `remote_path` instead of truncating/creating.
        #[serde(default, skip_serializing_if = "is_false")]
        append: bool,
    },
    PullFile {
        remote_path: String,
    },
    InstallApk {
        data_base64: String,
        #[serde(default = "default_true")]
        grant_permissions: bool,
        #[serde(default = "default_true")]
        replace: bool,
    },
    /// Begin a chunked APK install streaming directly into `pm install-write` without temporary files.
    InstallApkStart {
        total_size_bytes: u64,
        #[serde(default = "default_true")]
        grant_permissions: bool,
        #[serde(default = "default_true")]
        replace: bool,
    },
    /// Stream the next base64-encoded chunk of APK bytes for an active chunked install session.
    InstallApkChunk {
        session_id: String,
        data_base64: String,
    },
    /// Finalize and commit a chunked APK install session after all bytes have been streamed.
    InstallApkCommit {
        session_id: String,
    },
    /// Abort and abandon an in-progress chunked APK install session.
    InstallApkAbort {
        session_id: String,
    },
    LaunchApp {
        package: String,
        #[serde(default)]
        activity: Option<String>,
    },
    ClearAppData {
        package: String,
    },
    Logcat {
        #[serde(default = "default_logcat_lines")]
        lines: u32,
        #[serde(default)]
        filter: Option<String>,
    },
    UiTree {
        #[serde(default)]
        interactive_only: bool,
    },
    Screenshot {
        format: ImageFormat,
        #[serde(default)]
        max_dimension: Option<u32>,
    },
    Input {
        event: InputEvent,
    },
    WaitForElement {
        selector: ElementSelector,
        #[serde(default = "default_wait_timeout_ms")]
        timeout_ms: u64,
        #[serde(default = "default_poll_interval_ms")]
        poll_interval_ms: u64,
    },
    /// Toggle guest Ethernet (`eth0`) networking online or offline mid-session.
    SetNetwork {
        online: bool,
    },
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn default_logcat_lines() -> u32 {
    200
}

fn default_wait_timeout_ms() -> u64 {
    5_000
}

fn default_poll_interval_ms() -> u64 {
    100
}

/// RPC response returned by `slim-agentd` over `virtio-vsock` port 7000.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AgentResponse {
    Pong {
        boot_completed: bool,
        uptime_ms: u64,
    },
    Ok,
    ShellResult {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    FileData {
        data_base64: String,
        size_bytes: usize,
    },
    InstallSessionStarted {
        session_id: String,
    },
    InstallResult {
        exit_code: i32,
        output: String,
    },
    Logcat {
        lines: Vec<String>,
    },
    UiTree {
        #[serde(default)]
        nodes: Vec<UiNode>,
        /// Deprecated JSON-stringified copy kept optional for wire compatibility with older guests.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        json: String,
    },
    Screenshot {
        format: ImageFormat,
        width: u32,
        height: u32,
        /// Native guest display width in pixels prior to any `max_dimension` downscaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_width: Option<u32>,
        /// Native guest display height in pixels prior to any `max_dimension` downscaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_height: Option<u32>,
        /// Base64-encoded image bytes.
        data_base64: String,
    },
    ElementFound {
        node: UiNode,
        elapsed_ms: u64,
    },
    NetworkStatus {
        online: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ipv4: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Request sent from `slim-agentd` to platform-signed `SlimUiBridge` over `@slim_ui_bridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiBridgeRequest {
    UiTree {
        #[serde(default)]
        interactive_only: bool,
    },
    Screenshot {
        format: ImageFormat,
        #[serde(default)]
        max_dimension: Option<u32>,
    },
    Input {
        event: InputEvent,
    },
}

/// Response returned by `SlimUiBridge` over `@slim_ui_bridge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UiBridgeResponse {
    Ok,
    UiTree {
        nodes: Vec<UiNode>,
    },
    Screenshot {
        format: ImageFormat,
        width: u32,
        height: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_height: Option<u32>,
        data_base64: String,
    },
    Error {
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_node_selector_matches_nested_compose_tag() {
        let root = UiNode {
            class_name: Some("android.widget.FrameLayout".into()),
            bounds: [0, 0, 720, 1280],
            children: vec![UiNode {
                class_name: Some("android.widget.Button".into()),
                text: Some("Sign In".into()),
                test_tag: Some("login_submit".into()),
                bounds: [100, 500, 620, 580],
                clickable: true,
                enabled: true,
                visible: true,
                ..Default::default()
            }],
            ..Default::default()
        };

        let sel = ElementSelector {
            test_tag: Some("login_submit".into()),
            text_contains: Some("Sign".into()),
            ..Default::default()
        };
        let found = root.find_first(&sel).unwrap();
        assert_eq!(found.center(), (360, 540));
    }

    #[test]
    fn push_file_omits_append_when_false_and_roundtrips_chunked_install() {
        let single_push = AgentRequest::PushFile {
            remote_path: "/data/local/tmp/a.bin".into(),
            data_base64: "AAAA".into(),
            mode: Some(0o644),
            append: false,
        };
        let wire = serde_json::to_string(&single_push).unwrap();
        assert!(!wire.contains("append"));
        let decoded: AgentRequest = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, single_push);

        let start = AgentRequest::InstallApkStart {
            total_size_bytes: 100_000_000,
            grant_permissions: true,
            replace: false,
        };
        let roundtrip: AgentRequest =
            serde_json::from_str(&serde_json::to_string(&start).unwrap()).unwrap();
        assert_eq!(roundtrip, start);

        let started = AgentResponse::InstallSessionStarted {
            session_id: "42".into(),
        };
        let resp_rt: AgentResponse =
            serde_json::from_str(&serde_json::to_string(&started).unwrap()).unwrap();
        assert_eq!(resp_rt, started);
    }

    #[test]
    fn filter_interactive_prunes_wrappers_and_hoists_button_labels() {
        let tree = vec![UiNode {
            class_name: Some("android.widget.FrameLayout".into()),
            visible: true,
            children: vec![UiNode {
                class_name: Some("android.widget.LinearLayout".into()),
                visible: true,
                children: vec![
                    UiNode {
                        class_name: Some("android.widget.TextView".into()),
                        text: Some("Static heading".into()),
                        visible: true,
                        ..Default::default()
                    },
                    UiNode {
                        class_name: Some("android.widget.LinearLayout".into()),
                        clickable: true,
                        enabled: true,
                        visible: true,
                        bounds: [20, 200, 700, 280],
                        children: vec![
                            UiNode {
                                class_name: Some("android.widget.ImageView".into()),
                                content_desc: Some("Cookie icon".into()),
                                visible: true,
                                ..Default::default()
                            },
                            UiNode {
                                class_name: Some("android.widget.TextView".into()),
                                text: Some("Only necessary".into()),
                                visible: true,
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    },
                    UiNode {
                        class_name: Some("android.widget.FrameLayout".into()),
                        clickable: true,
                        enabled: true,
                        visible: true,
                        children: vec![UiNode {
                            class_name: Some("android.widget.ImageView".into()),
                            content_desc: Some("Close".into()),
                            visible: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    UiNode {
                        class_name: Some("android.widget.Button".into()),
                        text: Some("Hidden".into()),
                        clickable: true,
                        enabled: true,
                        visible: false,
                        ..Default::default()
                    },
                    UiNode {
                        class_name: Some("androidx.recyclerview.widget.RecyclerView".into()),
                        scrollable: true,
                        enabled: true,
                        visible: true,
                        children: vec![UiNode {
                            class_name: Some("android.widget.LinearLayout".into()),
                            visible: true,
                            children: vec![
                                UiNode {
                                    class_name: Some("android.widget.TextView".into()),
                                    text: Some("Section".into()),
                                    visible: true,
                                    ..Default::default()
                                },
                                UiNode {
                                    class_name: Some("android.widget.Button".into()),
                                    text: Some("Row Action".into()),
                                    clickable: true,
                                    enabled: true,
                                    visible: true,
                                    ..Default::default()
                                },
                            ],
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }];

        let filtered = UiNode::filter_interactive(tree);
        assert_eq!(filtered.len(), 3);

        // 1. Clickable container hoisted past FrameLayout/LinearLayout with child text preserved.
        assert!(filtered[0].clickable);
        assert_eq!(filtered[0].text.as_deref(), Some("Only necessary"));
        assert!(filtered[0].children.is_empty());

        // 2. Icon-only clickable container preserves descendant content_desc.
        assert!(filtered[1].clickable);
        assert_eq!(filtered[1].text, None);
        assert_eq!(filtered[1].content_desc.as_deref(), Some("Close"));
        assert!(filtered[1].children.is_empty());

        // 3. Scrollable list keeps interactive children hoisted past row wrappers, not static headers.
        assert!(filtered[2].scrollable);
        assert_eq!(filtered[2].text, None);
        assert_eq!(filtered[2].children.len(), 1);
        assert_eq!(filtered[2].children[0].text.as_deref(), Some("Row Action"));

        // Idempotent when applied a second time.
        assert_eq!(UiNode::filter_interactive(filtered.clone()), filtered);
    }

    #[test]
    fn agent_response_ui_tree_omits_empty_json_and_accepts_legacy_wire_format() {
        let resp = AgentResponse::UiTree {
            nodes: vec![UiNode {
                text: Some("OK".into()),
                clickable: true,
                visible: true,
                ..Default::default()
            }],
            json: String::new(),
        };
        let encoded = serde_json::to_string(&resp).unwrap();
        assert!(!encoded.contains("\"json\""));
        let decoded: AgentResponse = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, resp);

        // Legacy guest response carrying both `nodes` and `json` still deserializes cleanly.
        let legacy = r#"{"status":"ui_tree","nodes":[{"text":"OK","clickable":true,"visible":true}],"json":"[]"}"#;
        let legacy_decoded: AgentResponse = serde_json::from_str(legacy).unwrap();
        match legacy_decoded {
            AgentResponse::UiTree { nodes, .. } => {
                assert_eq!(nodes.len(), 1);
                assert_eq!(nodes[0].text.as_deref(), Some("OK"));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn selector_matches_normalized_whitespace_content_desc_and_compose_merged_buttons() {
        let root = UiNode {
            class_name: Some("android.widget.FrameLayout".into()),
            // Intentionally visible=false (Default) to verify find_first_visible still descends.
            children: vec![
                UiNode {
                    class_name: Some("android.widget.Button".into()),
                    text: Some("Only necessary".into()),
                    bounds: [0, 0, 100, 50],
                    clickable: true,
                    visible: false,
                    ..Default::default()
                },
                UiNode {
                    class_name: Some("android.view.View".into()),
                    bounds: [20, 400, 700, 480],
                    clickable: true,
                    enabled: true,
                    visible: true,
                    children: vec![UiNode {
                        class_name: Some("android.widget.TextView".into()),
                        text: Some("  Only\nnecessary\u{00a0} ".into()),
                        bounds: [200, 420, 520, 460],
                        visible: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                UiNode {
                    class_name: Some("android.widget.ImageButton".into()),
                    content_desc: Some("Navigate\u{00a0}up".into()),
                    bounds: [0, 80, 112, 192],
                    clickable: true,
                    enabled: true,
                    visible: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Skips invisible duplicate and matches the visible Compose clickable button via descendant text.
        let found = root
            .find_first_visible(&ElementSelector {
                text: Some("Only necessary".into()),
                ..Default::default()
            })
            .expect("should find visible Compose button");
        assert_eq!(found.bounds, [20, 400, 700, 480]);
        assert!(found.clickable);

        // Matches with irregular whitespace in selector as well.
        let found_ws = root
            .find_first_visible(&ElementSelector {
                text: Some("  Only   necessary \n".into()),
                ..Default::default()
            })
            .expect("should normalize selector whitespace");
        assert_eq!(found_ws.bounds, [20, 400, 700, 480]);

        // text_contains matches normalized merged text too.
        let found_sub = root
            .find_first_visible(&ElementSelector {
                text_contains: Some("necessary".into()),
                ..Default::default()
            })
            .expect("should match text_contains on Compose button");
        assert_eq!(found_sub.bounds, [20, 400, 700, 480]);

        // text and text_contains fall back to content_desc for icon/Compose buttons.
        let nav_by_text = root
            .find_first_visible(&ElementSelector {
                text: Some("Navigate up".into()),
                ..Default::default()
            })
            .expect("text selector should match normalized content_desc");
        assert_eq!(nav_by_text.bounds, [0, 80, 112, 192]);

        let nav_by_sub = root
            .find_first_visible(&ElementSelector {
                text_contains: Some("Navigate".into()),
                ..Default::default()
            })
            .expect("text_contains should match content_desc");
        assert_eq!(nav_by_sub.bounds, [0, 80, 112, 192]);

        let nav_by_cd = root
            .find_first_visible(&ElementSelector {
                content_desc: Some("Navigate up".into()),
                ..Default::default()
            })
            .expect("content_desc should normalize NBSP");
        assert_eq!(nav_by_cd.bounds, [0, 80, 112, 192]);
    }

    #[test]
    fn agent_response_screenshot_roundtrips_display_dimensions_and_accepts_legacy_wire_format() {
        let legacy = r#"{"status":"screenshot","format":"png","width":450,"height":800,"data_base64":"AAAA"}"#;
        let decoded: AgentResponse = serde_json::from_str(legacy).unwrap();
        assert_eq!(
            decoded,
            AgentResponse::Screenshot {
                format: ImageFormat::Png,
                width: 450,
                height: 800,
                display_width: None,
                display_height: None,
                data_base64: "AAAA".into(),
            }
        );

        let modern = AgentResponse::Screenshot {
            format: ImageFormat::Jpeg,
            width: 450,
            height: 800,
            display_width: Some(720),
            display_height: Some(1280),
            data_base64: "BBBB".into(),
        };
        let encoded = serde_json::to_string(&modern).unwrap();
        assert!(encoded.contains("\"display_width\":720"));
        assert!(encoded.contains("\"display_height\":1280"));
        let roundtrip: AgentResponse = serde_json::from_str(&encoded).unwrap();
        assert_eq!(roundtrip, modern);
    }
}
