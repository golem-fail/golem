package fail.golem.companion;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.res.Configuration;
import android.graphics.Color;
import android.inputmethodservice.InputMethodService;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.util.Base64;
import android.util.DisplayMetrics;
import android.util.Log;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.FrameLayout;
import android.widget.TextView;

import java.nio.charset.StandardCharsets;

/**
 * Headless IME used only by golem to commit arbitrary Unicode text into
 * the focused field — the path `adb shell input text` can't take
 * (ASCII-only). The host activates this IME (`ime enable` + `ime set`)
 * for the session, then commits text by broadcasting to the receiver
 * registered below; the service writes it through the standard
 * {@link InputConnection#commitText}, so native EditTexts and WebView
 * inputs both receive it.
 *
 * Its input view is a keyboard-sized area with no keys, so a flow sees
 * the keyboard cover the bottom of the screen as it would with the user's
 * keyboard. Text arrives as `input text` key events, which the service
 * passes to the field untouched, or by broadcast; never through taps.
 * The area's two buttons are for a person: one switches back to their
 * own keyboard, in case golem left its own selected, and one hides it.
 */
public class GolemImeService extends InputMethodService {

    private static final String TAG = "GolemIme";
    /** Broadcast action carrying text to commit. Package-targeted by
     *  the host (`am broadcast -p fail.golem.companion`). */
    static final String ACTION_INPUT = "fail.golem.companion.INPUT_TEXT";
    /** String extra: base64(UTF-8 bytes) of the text to commit. Base64
     *  sidesteps shell quoting and any argv charset ambiguity in
     *  `am broadcast`. A plaintext `msg` extra is accepted as a
     *  fallback for manual testing. */
    static final String EXTRA_B64 = "msg_b64";
    static final String EXTRA_PLAIN = "msg";
    /** Broadcast action carrying, in extra `id`, the keyboard golem's
     *  replaced: Android keeps no previous keyboard for one chosen by
     *  `ime set`, so only the host knows it. Kept in preferences, so the
     *  switch-back button still knows it after a crash or a reboot. */
    static final String ACTION_PREVIOUS = "fail.golem.companion.PREVIOUS_IME";
    private static final String PREFS = "golem_ime";
    private static final String PREF_PREVIOUS = "previous";

    private final BroadcastReceiver inputReceiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            if (ACTION_PREVIOUS.equals(intent.getAction())) {
                String id = intent.getStringExtra("id");
                if (id != null) {
                    getSharedPreferences(PREFS, MODE_PRIVATE).edit()
                            .putString(PREF_PREVIOUS, id).apply();
                    labelSwitchButton();
                }
                return;
            }
            String text = decode(intent);
            if (text == null) {
                setResult(1, "no text extra");
                return;
            }
            InputConnection ic = getCurrentInputConnection();
            if (ic == null) {
                // No field focused under this IME yet — the host
                // re-taps and retries. Report so `am broadcast -w`
                // surfaces it instead of silently dropping the text.
                Log.w(TAG, "commit skipped: no input connection");
                setResult(2, "no input connection");
                return;
            }
            ic.commitText(text, 1);
            showTyping();
            setResult(0, "ok");
        }

        private String decode(Intent intent) {
            String b64 = intent.getStringExtra(EXTRA_B64);
            if (b64 != null) {
                return new String(Base64.decode(b64, Base64.DEFAULT), StandardCharsets.UTF_8);
            }
            return intent.getStringExtra(EXTRA_PLAIN);
        }

        private void setResult(int code, String data) {
            if (isOrderedBroadcast()) {
                setResultCode(code);
                setResultData(data);
            }
        }
    };

    @Override
    public void onCreate() {
        super.onCreate();
        IntentFilter filter = new IntentFilter(ACTION_INPUT);
        filter.addAction(ACTION_PREVIOUS);
        // API 33+ requires an explicit export flag for runtime receivers.
        // The host (adb shell) is an external sender, so it must be exported.
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(inputReceiver, filter, Context.RECEIVER_EXPORTED);
        } else {
            registerReceiver(inputReceiver, filter);
        }
        Log.i(TAG, "GolemImeService created; listening for " + ACTION_INPUT);
    }

    @Override
    public void onDestroy() {
        handler.removeCallbacks(showIdle);
        try {
            unregisterReceiver(inputReceiver);
        } catch (IllegalArgumentException ignored) {
            // Not registered (onCreate failed) — nothing to undo.
        }
        super.onDestroy();
    }

    /** Share of the screen's height the area takes: about Gboard's keys
     *  (measured on a Pixel 8 Pro, API 36: 863 of 2992 px, above the bar
     *  the system adds under any IME). */
    private static final float PORTRAIT_SHARE = 0.29f;
    private static final float LANDSCAPE_SHARE = 0.5f;

    private static final String IDLE = "golem keyboard";
    private static final String TYPING = "golem is typing\u2026";
    /** How long after the last key or commit the label goes back to idle. */
    private static final long TYPING_SHOWN_MS = 1000;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Runnable showIdle = () -> setLabel(IDLE);
    private TextView label;
    private Button switchButton;

    private void setLabel(String text) {
        if (label != null) {
            label.setText(text);
        }
    }

    private void showTyping() {
        setLabel(TYPING);
        handler.removeCallbacks(showIdle);
        handler.postDelayed(showIdle, TYPING_SHOWN_MS);
    }

    /** `input text` key events reach the IME before the field. They are
     *  only noted here, then passed on untouched. */
    @Override
    public boolean onKeyDown(int keyCode, KeyEvent event) {
        if (keyCode != KeyEvent.KEYCODE_BACK) {
            showTyping();
        }
        return super.onKeyDown(keyCode, event);
    }

    /** The keyboard the switch-back button goes to: the one golem's
     *  replaced, else the first other enabled keyboard, else null. */
    private InputMethodInfo switchTarget() {
        InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
        if (imm == null) {
            return null;
        }
        String previous = getSharedPreferences(PREFS, MODE_PRIVATE).getString(PREF_PREVIOUS, null);
        InputMethodInfo other = null;
        for (InputMethodInfo info : imm.getEnabledInputMethodList()) {
            if (info.getId().equals(previous)) {
                return info;
            }
            if (other == null && !info.getPackageName().equals(getPackageName())
                    && !voiceOnly(info)) {
                other = info;
            }
        }
        return other;
    }

    /** For someone left with golem's keyboard selected: switches to their
     *  own, or opens the keyboard settings when there is none to switch
     *  to (or, before API 28, no way for an IME to switch). */
    private void switchBack() {
        InputMethodInfo target = switchTarget();
        if (target != null && Build.VERSION.SDK_INT >= 28) {
            switchInputMethod(target.getId());
            return;
        }
        Intent settings = new Intent(android.provider.Settings.ACTION_INPUT_METHOD_SETTINGS);
        settings.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        startActivity(settings);
    }

    private void labelSwitchButton() {
        if (switchButton == null) {
            return;
        }
        InputMethodInfo target = Build.VERSION.SDK_INT >= 28 ? switchTarget() : null;
        switchButton.setText(target == null
                ? "Keyboard settings"
                : "Switch to " + target.loadLabel(getPackageManager()));
    }

    @Override
    public void onStartInputView(EditorInfo info, boolean restarting) {
        super.onStartInputView(info, restarting);
        labelSwitchButton();
    }

    /** Voice input methods are enabled on many devices and aren't
     *  keyboards; a keyboard can declare no subtypes (Gboard adds its own
     *  at run time), so a method counts as voice only when all it
     *  declares are voice. */
    private static boolean voiceOnly(InputMethodInfo info) {
        int count = info.getSubtypeCount();
        for (int i = 0; i < count; i++) {
            if (!"voice".equals(info.getSubtypeAt(i).getMode())) {
                return false;
            }
        }
        return count > 0;
    }

    @Override
    public View onCreateInputView() {
        DisplayMetrics dm = getResources().getDisplayMetrics();
        Configuration config = getResources().getConfiguration();
        boolean landscape = config.orientation == Configuration.ORIENTATION_LANDSCAPE;
        boolean dark = (config.uiMode & Configuration.UI_MODE_NIGHT_MASK)
                == Configuration.UI_MODE_NIGHT_YES;
        int height = Math.round(dm.heightPixels * (landscape ? LANDSCAPE_SHARE : PORTRAIT_SHARE));
        int textColor = dark ? Color.rgb(0x9A, 0xA0, 0xA6) : Color.rgb(0x5F, 0x63, 0x68);

        FrameLayout area = new FrameLayout(this);
        area.setLayoutParams(new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, height));
        area.setMinimumHeight(height);
        area.setBackgroundColor(dark ? Color.rgb(0x20, 0x21, 0x24) : Color.rgb(0xE8, 0xEA, 0xED));

        label = new TextView(this);
        label.setText(IDLE);
        label.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
        label.setTextColor(textColor);
        area.addView(label, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER));

        LinearLayout buttons = new LinearLayout(this);
        buttons.setOrientation(LinearLayout.HORIZONTAL);
        switchButton = button("Switch keyboard", textColor, v -> switchBack());
        labelSwitchButton();
        buttons.addView(switchButton);
        buttons.addView(button("Hide", textColor, v -> requestHideSelf(0)));
        area.addView(buttons, new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP | Gravity.END));
        return area;
    }

    private Button button(String text, int color, View.OnClickListener onClick) {
        Button b = new Button(this, null, android.R.attr.borderlessButtonStyle);
        b.setText(text);
        b.setAllCaps(false);
        b.setTextColor(color);
        b.setTextSize(TypedValue.COMPLEX_UNIT_SP, 14);
        b.setOnClickListener(onClick);
        return b;
    }

    /** Shown even when the device reports a hardware keyboard, as emulators
     *  often do: the framework's default would hide the area there. */
    @Override
    public boolean onEvaluateInputViewShown() {
        super.onEvaluateInputViewShown();
        return true;
    }

    @Override
    public boolean onEvaluateFullscreenMode() {
        return false;
    }
}
