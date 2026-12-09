package dev.headsetworkspaces.quest;

import android.app.Activity;
import android.content.Context;
import android.text.Editable;
import android.text.Selection;
import android.text.SpannableStringBuilder;
import android.text.InputType;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowManager;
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
    static final int KEY = 4, SNAPSHOT = 5, REBASE = 6;

    /** Implemented in Rust (registered at runtime). */
    static native void onEdit(int kind, String text, int arg);

    /** A key of a physical keyboard (Linux scan code), in Rust too. */
    static native void onKey(int scanCode, boolean pressed);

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

    /** Keyboard visible as the system last said: 1 yes, 0 no, -1 unknown. */
    private static volatile int imeState = -1;

    public static int imeState() {
        return imeState;
    }

    private TextInput(Context context) {
        super(context);
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    /** Shows the keyboard (creates the field on first use). */
    public static void show(final Activity activity) {
        activity.runOnUiThread(() -> {
            if (view == null) {
                // Our window draws nothing and must not be fitted around the
                // keyboard: Quest's insets pass computed a negative inset
                // there and crashed the app (IllegalArgumentException in
                // WindowInsets.inset via PhoneWindow's default applier).
                Window w = activity.getWindow();
                w.setDecorFitsSystemWindows(false);
                w.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING
                        | WindowManager.LayoutParams.SOFT_INPUT_STATE_UNCHANGED);
                view = new TextInput(activity);
                // The system shows / hides the keyboard on its own too (its
                // hide key, focus changes): follow it here.
                view.setOnApplyWindowInsetsListener((v, insets) -> {
                    imeState = insets.isVisible(WindowInsets.Type.ime()) ? 1 : 0;
                    return insets;
                });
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

    /**
     * Keeps a copy of the recent text, so the keyboard sees what was typed
     * and can correct it (suggestions, autocorrect, swipe). The standard
     * editor does every edit on the copy; after each one, the text before
     * the cursor and where its composing part starts go to native code,
     * which turns the difference into edits on the desktop.
     */
    private static final class Connection extends BaseInputConnection {
        /** Older text is dropped past this (the desktop keeps it all). */
        private static final int KEEP = 400;
        private final SpannableStringBuilder text = new SpannableStringBuilder();

        Connection(View v) {
            super(v, true);
        }

        @Override
        public Editable getEditable() {
            return text;
        }

        private boolean report(boolean ok) {
            onEdit(SNAPSHOT, beforeCursor(), composingStart());
            if (text.length() > KEEP && composingStart() < 0) {
                // Older text dropped from the copy; native code re-bases.
                text.delete(0, text.length() - KEEP / 2);
                onEdit(REBASE, beforeCursor(), -1);
            }
            return ok;
        }

        private int cursor() {
            int c = Selection.getSelectionEnd(text);
            return (c < 0 || c > text.length()) ? text.length() : c;
        }

        private String beforeCursor() {
            return text.subSequence(0, cursor()).toString();
        }

        /** Where composing starts, if it ends at the cursor (usual); else -1. */
        private int composingStart() {
            int start = getComposingSpanStart(text);
            int end = getComposingSpanEnd(text);
            return (start >= 0 && end == cursor()) ? start : -1;
        }

        @Override
        public boolean commitText(CharSequence t, int newCursorPosition) {
            return report(super.commitText(t, newCursorPosition));
        }

        @Override
        public boolean setComposingText(CharSequence t, int newCursorPosition) {
            return report(super.setComposingText(t, newCursorPosition));
        }

        @Override
        public boolean setComposingRegion(int start, int end) {
            return report(super.setComposingRegion(start, end));
        }

        @Override
        public boolean finishComposingText() {
            return report(super.finishComposingText());
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            if (before > 0 && Selection.getSelectionEnd(text) <= 0) {
                // Nothing in the copy: delete on the desktop as a key.
                for (int i = 0; i < before; i++) onEdit(KEY, "", KeyEvent.KEYCODE_DEL);
                return true;
            }
            return report(super.deleteSurroundingText(before, after));
        }

        @Override
        public boolean setSelection(int start, int end) {
            return report(super.setSelection(start, end));
        }

        @Override
        public boolean sendKeyEvent(KeyEvent event) {
            if (event.getAction() == KeyEvent.ACTION_DOWN) {
                int code = event.getKeyCode();
                if (code == KeyEvent.KEYCODE_DEL && Selection.getSelectionEnd(text) > 0) {
                    // Gboard's backspace on our copy: same as the desktop's.
                    int end = Selection.getSelectionEnd(text);
                    text.delete(end - 1, end);
                    return report(true);
                }
                onEdit(KEY, "", code);
                if (code == KeyEvent.KEYCODE_ENTER) {
                    // A new line: what's before it is no longer editable.
                    removeComposingSpans(text);
                    text.clear();
                }
            }
            return true;
        }
    }

}
