package dev.headsetworkspaces.quest;

import android.app.Activity;
import android.content.Context;
import android.text.InputType;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;

/**
 * An invisible text field for the system keyboard (Gboard etc.).
 *
 * NativeActivity offers the keyboard a typeless field, so it sends only a
 * few key events: no letters, no voice input, no suggestions. This view
 * says "plain text" and forwards every edit to native code, which mirrors
 * it on the desktop.
 */
public final class TextInput extends View {
    /** Edit kinds for {@link #onEdit}. */
    static final int COMMIT = 0, COMPOSING = 1, FINISH = 2, DELETE = 3, KEY = 4;

    /** Implemented in Rust (registered at runtime). */
    static native void onEdit(int kind, String text, int arg);

    /** A key of a physical keyboard (Linux scan code), in Rust too. */
    static native void onKey(int scanCode, boolean pressed);

    /** A physical (not virtual) alphabetic keyboard is connected. */
    public static boolean hasPhysicalKeyboard() {
        for (int id : InputDevice.getDeviceIds()) {
            InputDevice d = InputDevice.getDevice(id);
            if (d != null
                    && !d.isVirtual()
                    && (d.getSources() & InputDevice.SOURCE_KEYBOARD) == InputDevice.SOURCE_KEYBOARD
                    && d.getKeyboardType() == InputDevice.KEYBOARD_TYPE_ALPHABETIC) {
                return true;
            }
        }
        return false;
    }

    /**
     * While this field has focus, the system keyboard (Gboard) gets the
     * physical keyboard's keys first and turns them into its own text (its
     * own layout, Ctrl+Space). Take them before it: they go to the desktop
     * as keys, where the desktop's layout applies.
     */
    @Override
    public boolean dispatchKeyEventPreIme(KeyEvent e) {
        InputDevice d = e.getDevice();
        int code = e.getKeyCode();
        boolean headsetButton = code == KeyEvent.KEYCODE_VOLUME_UP
                || code == KeyEvent.KEYCODE_VOLUME_DOWN
                || code == KeyEvent.KEYCODE_VOLUME_MUTE
                || code == KeyEvent.KEYCODE_POWER;
        if (d == null || d.isVirtual() || headsetButton || e.getScanCode() <= 0) {
            return super.dispatchKeyEventPreIme(e);
        }
        if (e.getAction() == KeyEvent.ACTION_DOWN && e.getRepeatCount() == 0) {
            onKey(e.getScanCode(), true);
        } else if (e.getAction() == KeyEvent.ACTION_UP) {
            onKey(e.getScanCode(), false);
        }
        return true;
    }

    private static TextInput view;

    private TextInput(Context context) {
        super(context);
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    /** Shows the keyboard (creates the field on first use). */
    public static void show(final Activity activity) {
        activity.runOnUiThread(() -> {
            if (view == null) {
                view = new TextInput(activity);
                activity.addContentView(view, new ViewGroup.LayoutParams(1, 1));
            }
            view.requestFocus();
            InputMethodManager imm =
                    (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
            imm.restartInput(view);
            imm.showSoftInput(view, 0);
        });
    }

    public static void hide(final Activity activity) {
        activity.runOnUiThread(() -> {
            if (view != null) {
                InputMethodManager imm =
                        (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
                imm.hideSoftInputFromWindow(view.getWindowToken(), 0);
            }
        });
    }

    @Override
    public boolean onCheckIsTextEditor() {
        return true;
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo out) {
        out.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_AUTO_CORRECT;
        out.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN
                | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_ACTION_NONE;
        return new Connection(this);
    }

    /** Forwards edits; keeps no text of its own (the desktop has it). */
    private static final class Connection extends BaseInputConnection {
        Connection(View v) {
            super(v, false);
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            onEdit(COMMIT, text.toString(), 0);
            return true;
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            onEdit(COMPOSING, text.toString(), 0);
            return true;
        }

        @Override
        public boolean finishComposingText() {
            onEdit(FINISH, "", 0);
            return true;
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            if (before > 0) onEdit(DELETE, "", before);
            if (after > 0) onEdit(DELETE, "", -after);
            return true;
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            if (event.getAction() == KeyEvent.ACTION_DOWN) {
                onEdit(KEY, "", event.getKeyCode());
            }
            return true;
        }

        @Override
        public CharSequence getTextBeforeCursor(int n, int flags) {
            return "";
        }

        @Override
        public CharSequence getTextAfterCursor(int n, int flags) {
            return "";
        }
    }
}
