use serde_json::{json, Value};

/// Complete MCP tool catalog defined in Section 6.3 of `docs/architecture.md`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        // Lifecycle tools
        tool(
            "emulator_acquire",
            "Lease an exclusive Slim Android Emulator instance for this session.",
            json!({
                "type": "object",
                "properties": {
                    "image": { "type": "string", "description": "Image tag or local bundle directory" },
                    "ram_mb": { "type": "integer", "description": "Guest RAM in MiB (default 768)" },
                    "offline": { "type": "boolean", "description": "Disable guest networking" },
                    "ttl_secs": { "type": "integer", "description": "Idle lease TTL in seconds" },
                    "wait_secs": { "type": "integer", "description": "Wait timeout if host capacity is full" }
                }
            }),
        ),
        tool(
            "emulator_release",
            "Release and destroy this session's leased emulator instance.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "emulator_status",
            "Inspect health and metadata of this session's leased emulator.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "emulator_info",
            "Return session-scoped ANDROID_SERIAL and lease metadata for running parallel Gradle/ADB commands.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "emulator_checkpoint",
            "Save a mid-session VM checkpoint (memory + CoW disks) under the given name.",
            json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Checkpoint identifier" }
                }
            }),
        ),
        tool(
            "emulator_rollback",
            "Roll back this session's emulator to a previously saved checkpoint.",
            json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Checkpoint identifier" }
                }
            }),
        ),
        // App & Shell tools
        tool(
            "install_apk",
            "Stream-install a local host APK directly into the guest package manager via vsock.",
            json!({
                "type": "object",
                "required": ["apk_path"],
                "properties": {
                    "apk_path": { "type": "string", "description": "Path to APK file on host" },
                    "grant_permissions": { "type": "boolean", "default": true },
                    "replace": { "type": "boolean", "default": true }
                }
            }),
        ),
        tool(
            "launch_app",
            "Launch an installed Android application by package name (and optional activity).",
            json!({
                "type": "object",
                "required": ["package"],
                "properties": {
                    "package": { "type": "string" },
                    "activity": { "type": "string" }
                }
            }),
        ),
        tool(
            "clear_app_data",
            "Clear all stored data and caches for an Android package (`pm clear`).",
            json!({
                "type": "object",
                "required": ["package"],
                "properties": {
                    "package": { "type": "string" }
                }
            }),
        ),
        tool(
            "shell",
            "Execute a shell command inside the guest over fast vsock RPC (no adb fork overhead).",
            json!({
                "type": "object",
                "required": ["command"],
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "default": 15000 }
                }
            }),
        ),
        tool(
            "logcat",
            "Fetch recent guest logcat lines, filter by buffer or since lease start, or clear buffers.",
            json!({
                "type": "object",
                "properties": {
                    "lines": { "type": "integer", "default": 200 },
                    "filter": { "type": "string", "description": "Optional logcat filter spec (e.g. 'MyTag:V *:S')" },
                    "buffer": {
                        "type": "string",
                        "enum": ["all", "main", "system", "crash", "events", "radio"],
                        "description": "Optional logcat buffer to read (e.g. 'crash' for crash-only checks)"
                    },
                    "since_lease_start": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, return only logcat entries recorded at or after this emulator lease started"
                    },
                    "clear": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, clear guest logcat buffers (logcat -b all -c) and return immediately"
                    }
                }
            }),
        ),
        tool(
            "set_network",
            "Toggle guest Ethernet (eth0) network connectivity online or offline mid-session. Going offline immediately cuts app TCP/HTTP/DNS traffic and updates Android ConnectivityManager; going online restores DHCP connectivity.",
            json!({
                "type": "object",
                "required": ["online"],
                "properties": {
                    "online": {
                        "type": "boolean",
                        "description": "true to enable network connectivity, false to take the emulator offline"
                    }
                }
            }),
        ),
        // UI & Vision tools
        tool(
            "screenshot",
            "Capture a fast (<50ms) screenshot directly from guest SurfaceControl via SlimUiBridge. Returns the image along with image dimensions (width, height), native display dimensions (display_width, display_height), and scale factors (scale_x, scale_y). Optionally writes the decoded image to a host file via save_path.",
            json!({
                "type": "object",
                "properties": {
                    "format": { "type": "string", "enum": ["png", "jpeg", "webp"], "default": "png" },
                    "max_dimension": { "type": "integer", "description": "Optional max width/height downscale for vision tokens" },
                    "save_path": { "type": "string", "description": "Optional host file path to write the decoded screenshot image (parent directories are created automatically)" }
                }
            }),
        ),
        tool(
            "ui_tree",
            "Dump the live Accessibility & Compose Semantics UI tree (<30ms), optionally pruned to interactive/visible nodes.",
            json!({
                "type": "object",
                "properties": {
                    "interactive_only": { "type": "boolean", "default": true }
                }
            }),
        ),
        tool(
            "tap",
            "Inject a fast touchscreen tap at pixel coordinates (x, y). Pass coordinate_space='screenshot' (or explicit image_width/image_height) to tap directly in downscaled screenshot coordinates without manual scaling.",
            json!({
                "type": "object",
                "required": ["x", "y"],
                "properties": {
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "coordinate_space": {
                        "type": "string",
                        "enum": ["display", "screenshot"],
                        "default": "display",
                        "description": "Coordinate space for (x, y): 'display' for native device pixels (default, matches ui_tree bounds) or 'screenshot' to auto-scale from the last screenshot."
                    },
                    "image_width": {
                        "type": "integer",
                        "description": "Optional source image width in pixels; paired with image_height to scale coordinates into native display space."
                    },
                    "image_height": {
                        "type": "integer",
                        "description": "Optional source image height in pixels; paired with image_width to scale coordinates into native display space."
                    }
                }
            }),
        ),
        tool(
            "type_text",
            "Type text into the currently focused guest input field.",
            json!({
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string" }
                }
            }),
        ),
        tool(
            "swipe",
            "Inject a touchscreen swipe gesture from (x1, y1) to (x2, y2). Pass coordinate_space='screenshot' (or explicit image_width/image_height) to swipe directly in downscaled screenshot coordinates.",
            json!({
                "type": "object",
                "required": ["x1", "y1", "x2", "y2"],
                "properties": {
                    "x1": { "type": "integer" },
                    "y1": { "type": "integer" },
                    "x2": { "type": "integer" },
                    "y2": { "type": "integer" },
                    "duration_ms": { "type": "integer", "default": 250 },
                    "coordinate_space": {
                        "type": "string",
                        "enum": ["display", "screenshot"],
                        "default": "display",
                        "description": "Coordinate space for swipe endpoints: 'display' for native device pixels (default) or 'screenshot' to auto-scale from the last screenshot."
                    },
                    "image_width": {
                        "type": "integer",
                        "description": "Optional source image width in pixels; paired with image_height to scale coordinates into native display space."
                    },
                    "image_height": {
                        "type": "integer",
                        "description": "Optional source image height in pixels; paired with image_width to scale coordinates into native display space."
                    }
                }
            }),
        ),
        tool(
            "press_key",
            "Inject an Android KeyEvent keycode (e.g. 4=BACK, 3=HOME, 66=ENTER).",
            json!({
                "type": "object",
                "required": ["keycode"],
                "properties": {
                    "keycode": { "type": "integer" }
                }
            }),
        ),
        tool(
            "wait_for_element",
            "Poll guest UI tree inside the VM until an element matching the selector appears.",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "text_contains": { "type": "string" },
                    "resource_id": { "type": "string" },
                    "content_desc": { "type": "string" },
                    "test_tag": { "type": "string" },
                    "class_name": { "type": "string" },
                    "timeout_ms": { "type": "integer", "default": 5000 },
                    "poll_interval_ms": { "type": "integer", "default": 100 }
                }
            }),
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}
