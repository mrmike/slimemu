package dev.slimemu.uibridge;

import android.accessibilityservice.AccessibilityServiceInfo;
import android.app.UiAutomation;
import android.app.UiAutomationConnection;
import android.graphics.Bitmap;
import android.graphics.Rect;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Base64;
import android.util.Log;
import android.view.InputDevice;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.accessibility.AccessibilityWindowInfo;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Persistent platform-privileged UI automation daemon for Slim Android Emulator (Section 6.2).
 *
 * <p>Listens on abstract Unix socket {@code @slim_ui_bridge} using 4-byte big-endian length-prefixed
 * JSON frames matching {@code slim_proto::UiBridgeRequest} / {@code UiBridgeResponse}.
 */
public final class SlimUiBridgeMain {
    private static final String TAG = "SlimUiBridge";
    private static final String SOCKET_NAME = "slim_ui_bridge";
    private static final int MAX_FRAME_LEN = 64 * 1024 * 1024;

    private final UiAutomation uiAutomation;
    private final ExecutorService workers = Executors.newCachedThreadPool();
    private final ThreadLocal<ByteArrayOutputStream> encodeBuffers =
            ThreadLocal.withInitial(() -> new ByteArrayOutputStream(64 * 1024));

    private SlimUiBridgeMain(UiAutomation uiAutomation) {
        this.uiAutomation = uiAutomation;
    }

    public static void main(String[] args) throws Exception {
        Looper.prepareMainLooper();
        HandlerThread automationThread = new HandlerThread("SlimUiAutomation");
        automationThread.start();

        UiAutomation automation = new UiAutomation(
                automationThread.getLooper(),
                new UiAutomationConnection());
        automation.connect(UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES);

        // Enable multi-window accessibility inspection so dialogs, bottom sheets, consent modals,
        // and Jetpack Compose popups rendered in separate windows appear in ui_tree/wait_for_element.
        AccessibilityServiceInfo info = automation.getServiceInfo();
        if (info != null) {
            info.flags |= AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
                    | AccessibilityServiceInfo.FLAG_REPORT_VIEW_IDS;
            automation.setServiceInfo(info);
        }

        SlimUiBridgeMain bridge = new SlimUiBridgeMain(automation);
        bridge.serve();
    }

    private void serve() throws IOException {
        try (LocalServerSocket server = new LocalServerSocket(SOCKET_NAME)) {
            Log.i(TAG, "Listening on @" + SOCKET_NAME);
            while (true) {
                LocalSocket client = server.accept();
                workers.submit(() -> handleClient(client));
            }
        }
    }

    private void handleClient(LocalSocket client) {
        try (LocalSocket c = client;
             DataInputStream in = new DataInputStream(c.getInputStream());
             DataOutputStream out = new DataOutputStream(c.getOutputStream())) {

            // Keep connection alive across requests so slim-streamd can pull frames at high FPS
            // without per-frame Unix socket / worker thread churn.
            while (true) {
                int len = in.readInt();
                if (len <= 0 || len > MAX_FRAME_LEN) {
                    writeResponse(out, errorJson("invalid_frame", "frame size out of bounds: " + len));
                    return;
                }
                byte[] payload = new byte[len];
                in.readFully(payload);

                JSONObject req = new JSONObject(new String(payload, StandardCharsets.UTF_8));
                JSONObject resp = dispatch(req);
                writeResponse(out, resp);
            }
        } catch (EOFException ignored) {
            // Client closed cleanly.
        } catch (Exception e) {
            Log.e(TAG, "Client handler error", e);
        }
    }

    private JSONObject dispatch(JSONObject req) throws JSONException {
        String op = req.optString("op", "");
        switch (op) {
            case "ui_tree":
                return handleUiTree(req.optBoolean("interactive_only", false));
            case "screenshot":
                return handleScreenshot(
                        req.optString("format", "png"),
                        req.isNull("max_dimension") ? 0 : req.optInt("max_dimension", 0));
            case "input":
                return handleInput(req.getJSONObject("event"));
            default:
                return errorJson("unknown_op", "unsupported UiBridge op: " + op);
        }
    }

    private JSONObject handleUiTree(boolean interactiveOnly) throws JSONException {
        JSONArray nodes = new JSONArray();
        List<AccessibilityWindowInfo> windows = uiAutomation.getWindows();
        boolean collectedFromWindows = false;

        if (windows != null && !windows.isEmpty()) {
            // Traverse highest z-order windows first (focused/active overlays, dialogs, sheets,
            // and Compose popups before underlying activity windows).
            List<AccessibilityWindowInfo> ordered = new ArrayList<>(windows.size());
            for (AccessibilityWindowInfo window : windows) {
                if (window != null) {
                    ordered.add(window);
                }
            }
            ordered.sort((a, b) -> {
                int cmp = Boolean.compare(b.isFocused(), a.isFocused());
                if (cmp != 0) return cmp;
                cmp = Boolean.compare(b.isActive(), a.isActive());
                if (cmp != 0) return cmp;
                return Integer.compare(b.getLayer(), a.getLayer());
            });

            try {
                for (AccessibilityWindowInfo window : ordered) {
                    if (window.getType() == AccessibilityWindowInfo.TYPE_ACCESSIBILITY_OVERLAY) {
                        continue;
                    }
                    AccessibilityNodeInfo root = window.getRoot();
                    if (root == null) continue;
                    try {
                        serializeNodeInto(root, interactiveOnly, nodes);
                        collectedFromWindows = true;
                    } finally {
                        root.recycle();
                    }
                }
            } finally {
                for (AccessibilityWindowInfo window : ordered) {
                    window.recycle();
                }
            }
        }

        if (!collectedFromWindows) {
            AccessibilityNodeInfo root = uiAutomation.getRootInActiveWindow();
            if (root != null) {
                try {
                    serializeNodeInto(root, interactiveOnly, nodes);
                } finally {
                    root.recycle();
                }
            }
        }

        return new JSONObject()
                .put("status", "ui_tree")
                .put("nodes", nodes);
    }

    private static boolean isInteractive(AccessibilityNodeInfo node) {
        if (!node.isVisibleToUser()) {
            return false;
        }
        return node.isClickable()
                || node.isLongClickable()
                || node.isScrollable()
                || node.isFocused()
                || (node.isEnabled() && (node.isEditable() || node.isCheckable()));
    }

    private void serializeNodeInto(
            AccessibilityNodeInfo node, boolean interactiveOnly, JSONArray out) throws JSONException {
        boolean visible = node.isVisibleToUser();
        boolean clickable = node.isClickable() || node.isLongClickable();
        boolean scrollable = node.isScrollable();

        if (interactiveOnly && !isInteractive(node)) {
            int count = node.getChildCount();
            for (int i = 0; i < count; i++) {
                AccessibilityNodeInfo child = node.getChild(i);
                if (child == null) continue;
                try {
                    serializeNodeInto(child, true, out);
                } finally {
                    child.recycle();
                }
            }
            return;
        }

        JSONArray childrenJson = new JSONArray();
        int count = node.getChildCount();
        for (int i = 0; i < count; i++) {
            AccessibilityNodeInfo child = node.getChild(i);
            if (child == null) continue;
            try {
                serializeNodeInto(child, interactiveOnly, childrenJson);
            } finally {
                child.recycle();
            }
        }

        String text = nonBlank(node.getText());
        String contentDesc = nonBlank(node.getContentDescription());
        if (interactiveOnly && clickable && !scrollable) {
            if (text == null) {
                StringBuilder hoisted = new StringBuilder();
                collectDescendantLabels(node, false, hoisted);
                if (hoisted.length() > 0) {
                    text = hoisted.toString();
                }
            }
            if (text == null && contentDesc == null) {
                StringBuilder hoisted = new StringBuilder();
                collectDescendantLabels(node, true, hoisted);
                if (hoisted.length() > 0) {
                    contentDesc = hoisted.toString();
                }
            }
        }

        String resourceId = node.getViewIdResourceName();

        // Jetpack Compose maps Modifier.testTag(...) onto viewIdResourceName when testTagsAsResourceId=true.
        String testTag = (resourceId != null && !resourceId.contains(":id/")) ? resourceId : null;

        Rect r = new Rect();
        node.getBoundsInScreen(r);

        JSONObject obj = new JSONObject();
        if (node.getClassName() != null) obj.put("class_name", node.getClassName().toString());
        if (node.getPackageName() != null) obj.put("package_name", node.getPackageName().toString());
        if (text != null) obj.put("text", text);
        if (contentDesc != null) obj.put("content_desc", contentDesc);
        if (resourceId != null) obj.put("resource_id", resourceId);
        if (testTag != null) obj.put("test_tag", testTag);
        obj.put("bounds", new JSONArray().put(r.left).put(r.top).put(r.right).put(r.bottom));
        obj.put("clickable", clickable);
        obj.put("enabled", node.isEnabled());
        obj.put("focused", node.isFocused());
        obj.put("scrollable", scrollable);
        obj.put("visible", visible);
        if (childrenJson.length() > 0) {
            obj.put("children", childrenJson);
        }
        out.put(obj);
    }

    private static void collectDescendantLabels(
            AccessibilityNodeInfo parent, boolean useContentDesc, StringBuilder out) {
        int count = parent.getChildCount();
        for (int i = 0; i < count; i++) {
            AccessibilityNodeInfo child = parent.getChild(i);
            if (child == null) continue;
            try {
                if (isInteractive(child)) {
                    continue;
                }
                if (child.isVisibleToUser()) {
                    String label = nonBlank(
                            useContentDesc ? child.getContentDescription() : child.getText());
                    if (label != null) {
                        if (out.length() > 0) {
                            out.append(' ');
                        }
                        out.append(label);
                    }
                }
                collectDescendantLabels(child, useContentDesc, out);
            } finally {
                child.recycle();
            }
        }
    }

    private static String nonBlank(CharSequence cs) {
        if (cs == null) return null;
        String trimmed = cs.toString().trim();
        return trimmed.isEmpty() ? null : trimmed;
    }

    private JSONObject handleScreenshot(String format, int maxDimension) throws JSONException {
        Bitmap bitmap = uiAutomation.takeScreenshot();
        if (bitmap == null) {
            return errorJson("capture_failed", "UiAutomation.takeScreenshot returned null");
        }
        try {
            int displayWidth = bitmap.getWidth();
            int displayHeight = bitmap.getHeight();
            Bitmap target = bitmap;
            if (maxDimension > 0) {
                int maxSide = Math.max(displayWidth, displayHeight);
                if (maxSide > maxDimension) {
                    float scale = (float) maxDimension / (float) maxSide;
                    int w = Math.max(1, Math.round(displayWidth * scale));
                    int h = Math.max(1, Math.round(displayHeight * scale));
                    target = Bitmap.createScaledBitmap(bitmap, w, h, true);
                }
            }
            try {
                Bitmap.CompressFormat compressFormat;
                int quality;
                switch (format) {
                    case "jpeg":
                        compressFormat = Bitmap.CompressFormat.JPEG;
                        quality = 70;
                        break;
                    case "webp":
                        compressFormat = Bitmap.CompressFormat.WEBP_LOSSY;
                        quality = 75;
                        break;
                    default:
                        compressFormat = Bitmap.CompressFormat.PNG;
                        quality = 100;
                        format = "png";
                        break;
                }
                ByteArrayOutputStream baos = encodeBuffers.get();
                baos.reset();
                target.compress(compressFormat, quality, baos);
                String encoded = Base64.encodeToString(baos.toByteArray(), Base64.NO_WRAP);
                return new JSONObject()
                        .put("status", "screenshot")
                        .put("format", format)
                        .put("width", target.getWidth())
                        .put("height", target.getHeight())
                        .put("display_width", displayWidth)
                        .put("display_height", displayHeight)
                        .put("data_base64", encoded);
            } finally {
                if (target != bitmap) {
                    target.recycle();
                }
            }
        } finally {
            bitmap.recycle();
        }
    }

    private JSONObject handleInput(JSONObject event) throws JSONException {
        String kind = event.optString("kind", "");
        switch (kind) {
            case "tap":
                injectTap(event.getInt("x"), event.getInt("y"), 20);
                return new JSONObject().put("status", "ok");
            case "long_press":
                injectTap(event.getInt("x"), event.getInt("y"), event.optInt("duration_ms", 600));
                return new JSONObject().put("status", "ok");
            case "swipe":
                injectSwipe(
                        event.getInt("x1"),
                        event.getInt("y1"),
                        event.getInt("x2"),
                        event.getInt("y2"),
                        event.optInt("duration_ms", 250));
                return new JSONObject().put("status", "ok");
            case "type_text":
                injectText(event.getString("text"));
                return new JSONObject().put("status", "ok");
            case "press_key":
                injectKeyCode(event.getInt("keycode"));
                return new JSONObject().put("status", "ok");
            default:
                return errorJson("unknown_input", "unsupported input kind: " + kind);
        }
    }

    private void injectTap(float x, float y, int holdMs) {
        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x, y, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        uiAutomation.injectInputEvent(down, false);
        down.recycle();

        SystemClock.sleep(Math.max(10, holdMs));

        long upTime = SystemClock.uptimeMillis();
        MotionEvent up = MotionEvent.obtain(downTime, upTime, MotionEvent.ACTION_UP, x, y, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        uiAutomation.injectInputEvent(up, false);
        up.recycle();
    }

    private void injectSwipe(float x1, float y1, float x2, float y2, int durationMs) {
        int steps = Math.max(4, Math.min(24, durationMs / 16));
        int stepSleepMs = Math.max(4, durationMs / steps);
        long downTime = SystemClock.uptimeMillis();
        MotionEvent down = MotionEvent.obtain(downTime, downTime, MotionEvent.ACTION_DOWN, x1, y1, 0);
        down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        uiAutomation.injectInputEvent(down, false);
        down.recycle();

        for (int i = 1; i <= steps; i++) {
            float t = (float) i / (float) steps;
            float cx = x1 + (x2 - x1) * t;
            float cy = y1 + (y2 - y1) * t;
            SystemClock.sleep(stepSleepMs);
            MotionEvent move = MotionEvent.obtain(
                    downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, cx, cy, 0);
            move.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            uiAutomation.injectInputEvent(move, false);
            move.recycle();
        }

        MotionEvent up = MotionEvent.obtain(
                downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_UP, x2, y2, 0);
        up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
        uiAutomation.injectInputEvent(up, false);
        up.recycle();
    }

    private void injectText(String text) {
        if (text == null || text.isEmpty()) return;
        KeyCharacterMap map = KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
        String normalized = text.replace("\r\n", "\n").replace('\r', '\n');
        KeyEvent[] bulk = map.getEvents(normalized.toCharArray());
        if (bulk != null && normalized.indexOf('\n') < 0 && normalized.indexOf('\t') < 0) {
            for (KeyEvent ev : bulk) {
                uiAutomation.injectInputEvent(ev, false);
            }
            return;
        }
        // Fallback per-character so newlines/tabs and non-ASCII characters never drop the rest of the string.
        for (int i = 0; i < normalized.length(); i++) {
            char ch = normalized.charAt(i);
            if (ch == '\n') {
                injectKeyCode(KeyEvent.KEYCODE_ENTER);
                continue;
            }
            if (ch == '\t') {
                injectKeyCode(KeyEvent.KEYCODE_TAB);
                continue;
            }
            KeyEvent[] charEvents = map.getEvents(new char[] { ch });
            if (charEvents != null) {
                for (KeyEvent ev : charEvents) {
                    uiAutomation.injectInputEvent(ev, false);
                }
            } else {
                long now = SystemClock.uptimeMillis();
                KeyEvent multi = new KeyEvent(
                        now, String.valueOf(ch), KeyCharacterMap.VIRTUAL_KEYBOARD, 0);
                uiAutomation.injectInputEvent(multi, false);
            }
        }
    }

    private void injectKeyCode(int keycode) {
        long now = SystemClock.uptimeMillis();
        KeyEvent down = new KeyEvent(now, now, KeyEvent.ACTION_DOWN, keycode, 0);
        KeyEvent up = new KeyEvent(now, now + 10, KeyEvent.ACTION_UP, keycode, 0);
        uiAutomation.injectInputEvent(down, false);
        uiAutomation.injectInputEvent(up, false);
    }

    private static void writeResponse(DataOutputStream out, JSONObject resp) throws IOException {
        byte[] bytes = resp.toString().getBytes(StandardCharsets.UTF_8);
        out.writeInt(bytes.length);
        out.write(bytes);
        out.flush();
    }

    private static JSONObject errorJson(String code, String message) {
        try {
            return new JSONObject()
                    .put("status", "error")
                    .put("code", code)
                    .put("message", message);
        } catch (JSONException e) {
            throw new RuntimeException(e);
        }
    }
}
