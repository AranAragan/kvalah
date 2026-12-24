package lab.kvalah.mt01;

import android.app.Activity;
import android.app.AlertDialog;
import android.app.KeyguardManager;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.BroadcastReceiver;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.graphics.Typeface;
import android.graphics.drawable.Icon;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.AtomicFile;
import android.util.Base64;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.net.Inet4Address;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.time.LocalDate;
import java.util.concurrent.TimeUnit;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Owner-approved, finite LAN transfers. No boot, wake or automatic restart. */
public final class Lab extends Activity {
    private static final String START = "lab.kvalah.mt01.START";
    private static final String START_QUOTA = "lab.kvalah.mt01.START_QUOTA";
    private static final String STOP = "lab.kvalah.mt01.STOP";
    private static final String CAMPAIGN = "lab.kvalah.mt01.CAMPAIGN";
    private static final String CAMPAIGN_START = "lab.kvalah.mt01.CAMPAIGN_START";
    private static final String CAMPAIGN_REFRESH = "lab.kvalah.mt01.CAMPAIGN_REFRESH";
    private static final String USB = "lab.kvalah.mt01.USB";
    private static final String SHORT = "lab.kvalah.mt01.SHORT_READ";
    private static final String CACHE_QUALIFICATION = "lab.kvalah.mt01.CACHE_QUALIFICATION_V1";
    private static final String UI_QUALIFICATION = "lab.kvalah.mt01.UI_QUALIFICATION_V1";
    private static final String SHORT_GRANT = "mt013-short-reads.json";
    private static final String QUALIFICATION_GRANT = "mt013-cache-qualification.json";
    private static final String UI_READS = "mt013-ui-s21-reads.json";
    private static final String UI_USED = "mt013-ui-qualification-used-v1";
    private static final String UI_REGISTRATION =
            "d5c5ab3718fd763364d80491ca00268338b3c91638f69373a356d273b1a58a2a";
    private static final int UI_READ_COUNT = 105;
    private static final long UI_WIRE_BOUND = (1L << 20) + (UI_READ_COUNT + 1L) * 6656;
    enum UsbPurpose {
        SERIES, CACHE_QUALIFICATION, UI_QUALIFICATION
    }
    private static final String READY = "Автозапуск выключен";
    // Main looper only. No intent, saved state or previous service can arm this.
    private static final Series series = new Series();
    private static String activeRun;
    private static volatile String listenerRun;
    private static final int OUTCOME_LIMIT = 8192;
    private static String readiness;
    private String phonePin;
    private static volatile String status = "Можно запустить один сеанс или разрешить серию";
    private static volatile String quotaStatus = "";
    private static volatile boolean running;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private TextView message;
    private Button start;
    private Button quota;
    private Button allowSeries;
    private Button allowQualification;
    private Button allowUiQualification;
    private boolean uiReadAssetPresent;
    private TextView seriesState;
    private TextView quotaMessage;
    private boolean identityReady;
    private CampaignRequest proposal;
    private final Runnable refresh = new Runnable() {
        @Override public void run() {
            message.setText(status);
            boolean armed = series.live(SystemClock.elapsedRealtime(), System.currentTimeMillis());
            boolean idle = !running && series.pending == null;
            start.setEnabled(identityReady && idle && !armed);
            quota.setEnabled(identityReady && idle && !armed);
            allowSeries.setEnabled(identityReady && idle && !armed && proposal == null);
            allowQualification.setEnabled(allowSeries.isEnabled());
            allowUiQualification.setEnabled(allowSeries.isEnabled() && uiReadAssetPresent && !uiConsumed(Lab.this));
            String slots = series.purpose == UsbPurpose.SERIES
                    ? "Разрешено MSI · коротких запусков " + (series.shortUsed ? 0 : 1)
                        + " · полных " + (16 - series.campaigns)
                    : (series.purpose == UsbPurpose.UI_QUALIFICATION ? "Проверка интерфейса" : "Проверка кэша")
                        + " · запусков " + (series.shortUsed ? 0 : 1);
            seriesState.setText(armed ? slots + " · осталось "
                    + ((series.deadline - SystemClock.elapsedRealtime() + 59999) / 60000) + " мин."
                    : READY);
            quotaMessage.setText(quotaStatus);
            quotaMessage.setVisibility(quotaStatus.isEmpty() ? android.view.View.GONE : android.view.View.VISIBLE);
            ui.postDelayed(this, 300);
        }
    };

    private static File store(Context context) {
        return context.getNoBackupFilesDir();
    }

    private static boolean uiConsumed(Context context) {
        return new File(store(context), UI_USED).exists();
    }

    private static Process child(Context context, String... args) throws IOException {
        String[] cmd = new String[args.length + 1];
        cmd[0] = new File(context.getApplicationInfo().nativeLibraryDir, "libkvmt.so").getPath();
        System.arraycopy(args, 0, cmd, 1, args.length);
        return new ProcessBuilder(cmd).directory(store(context)).redirectErrorStream(true).start();
    }

    private static byte[] readBounded(InputStream input, int limit) throws IOException {
        ByteArrayOutputStream output = new ByteArrayOutputStream();
        byte[] buffer = new byte[2048];
        int next;
        try (InputStream source = input) {
            while ((next = source.read(buffer)) != -1) {
                if (next > limit - output.size()) throw new IOException("campaign_file_bound");
                output.write(buffer,0,next);
            }
        }
        return output.toByteArray();
    }

    private static void writePrivate(Context context, String name, byte[] bytes) throws IOException {
        AtomicFile file = new AtomicFile(new File(store(context),name));
        FileOutputStream output = file.startWrite();
        try {
            output.write(bytes);
            file.finishWrite(output);
        } catch (IOException failed) {
            file.failWrite(output);
            throw failed;
        }
    }

    private static final class CampaignRequest {
        final String scope;
        final String run;
        final int cache;
        final long expires;

        CampaignRequest(Intent intent) throws IOException {
            scope = intent.getStringExtra("mt013_scope");
            run = intent.getStringExtra("mt013_run");
            cache = intent.getIntExtra("mt013_cache",-1);
            expires = intent.getLongExtra("mt013_expires_ms",0);
            long now = System.currentTimeMillis();
            if (scope == null || !scope.matches("[0-9a-f]{64}") || run == null || !run.matches("[0-9a-f]{16}")
                    || (cache != 0 && cache != 512) || expires <= now || expires - now > 900_000) {
                throw new IOException("campaign_scope");
            }
        }

        void into(Intent intent) {
            intent.putExtra("mt013_scope",scope).putExtra("mt013_run",run)
                    .putExtra("mt013_cache",cache).putExtra("mt013_expires_ms",expires);
        }
    }

    // A finite list of one-time permissions for this app process and this boot.
    // Both clocks bound the window. Slots are consumed before service dispatch.
    static final class Series {
        static final long WINDOW_MS = 4 * 60 * 60 * 1000L;
        private final java.util.Set<String> runs = new java.util.HashSet<>();
        private final java.util.Set<String> scopes = new java.util.HashSet<>();
        long deadline;
        long wallEnd;
        String pending;
        int campaigns;
        boolean shortUsed;
        UsbPurpose purpose = UsbPurpose.SERIES;

        void arm(long elapsed, long wall) {
            arm(elapsed,wall,UsbPurpose.SERIES);
        }

        void arm(long elapsed, long wall, UsbPurpose requested) {
            if (live(elapsed,wall) || pending != null) throw new IllegalStateException();
            runs.clear();
            scopes.clear();
            deadline = Math.addExact(elapsed,WINDOW_MS);
            wallEnd = Math.addExact(wall,WINDOW_MS);
            shortUsed = false;
            campaigns = 0;
            purpose = requested;
        }

        void revoke() {
            deadline = wallEnd = 0;
            pending = null;
        }

        boolean live(long elapsed, long wall) {
            if (deadline <= elapsed || elapsed < deadline - WINDOW_MS ||
                    wallEnd <= wall || wall < wallEnd - WINDOW_MS) {
                revoke();
                return false;
            }
            return true;
        }

        boolean take(String run, String scope, long expires, long elapsed, long wall) {
            return take(run,scope,expires,elapsed,wall,UsbPurpose.SERIES);
        }

        boolean take(String run, String scope, long expires, long elapsed, long wall, UsbPurpose requested) {
            if (!live(elapsed,wall) || pending != null || run == null
                    || !run.matches("[0-9a-f]{16}") || runs.contains(run)
                    || purpose != requested || (requested == UsbPurpose.CACHE_QUALIFICATION && scope != null)
                    || (requested == UsbPurpose.UI_QUALIFICATION
                        && (scope == null || run.equals("0000000000000000")))) return false;
            if (scope == null) {
                if (shortUsed || expires != 0 || deadline - elapsed < 900_000 || wallEnd - wall < 900_000)
                    return false;
                shortUsed = true;
            } else {
                if (!scope.matches("[0-9a-f]{64}") || scopes.contains(scope)
                        || expires <= wall || expires - wall > 900_000 || expires > wallEnd
                        || expires - wall > deadline - elapsed) return false;
                if (requested == UsbPurpose.UI_QUALIFICATION) {
                    if (shortUsed) return false;
                    shortUsed = true;
                } else {
                    if (campaigns >= 16) return false;
                    campaigns++;
                }
                scopes.add(scope);
            }
            runs.add(run);
            pending = run;
            return true;
        }

        boolean permitsRefresh(String run, String active, String listening, long elapsed, long wall) {
            return active != null && active.equals(run) && listening == null && pending == null
                    && runs.contains(active) && purpose != UsbPurpose.CACHE_QUALIFICATION
                    && live(elapsed,wall);
        }

        boolean accept(String run, long elapsed, long wall) {
            return accept(run,elapsed,wall,UsbPurpose.SERIES);
        }

        boolean accept(String run, long elapsed, long wall, UsbPurpose requested) {
            if (!live(elapsed,wall) || pending == null || !pending.equals(run)
                    || purpose != requested) return false;
            pending = null;
            return true;
        }
    }

    private static boolean unlocked(Context context) {
        PowerManager power = context.getSystemService(PowerManager.class);
        KeyguardManager keys = context.getSystemService(KeyguardManager.class);
        return power != null && keys != null && power.isInteractive()
                && !keys.isKeyguardLocked() && !keys.isDeviceLocked();
    }

    private void localSeriesConsent(UsbPurpose requested) {
        if (running || !identityReady || proposal != null || !unlocked(this)) return;
        boolean uiOnly = requested == UsbPurpose.UI_QUALIFICATION;
        boolean cacheOnly = requested == UsbPurpose.CACHE_QUALIFICATION;
        if (uiOnly && (!uiReadAssetPresent || uiConsumed(this))) return;
        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle(uiOnly ? "Разрешить проверку интерфейса с MSI?"
                        : cacheOnly ? "Разрешить проверку кэша с MSI?" : "Разрешить запуск с MSI?")
                .setMessage((uiOnly
                        ? "Один сеанс проверки интерфейса на 105 чтений. "
                          + "Разрешение действует до 4 часов или до остановки приложения. "
                          + "Сеанс длится до 15 минут. Для старта телефон должен быть разблокирован."
                        : cacheOnly
                        ? "Один лабораторный сеанс проверки кэша на 12 чтений. "
                          + "Разрешение действует до 4 часов или до остановки приложения. "
                          + "Сеанс длится до 15 минут. Для старта телефон должен быть разблокирован."
                        : "Только для этой лаборатории на 4 часа или до остановки приложения. "
                        + "Разрешить один короткий сеанс на 15 чтений и до 16 сеансов MT01.3 "
                        + "с отдельной подписью MSI. До 15 минут каждый. Только чтение, без загрузки "
                        + "новых фрагментов. Запуск возможен при разблокированном экране. "
                        + "Кнопка «Остановить» отзывает всю серию.") + "\n\nMSI\n" + Enrollment.PIN)
                .setNegativeButton("Отмена",null)
                .setPositiveButton(requested == UsbPurpose.SERIES ? "Разрешить серию" : "Разрешить проверку",(d, which) -> {
                    long now = SystemClock.elapsedRealtime(), wall = System.currentTimeMillis();
                    if (!running && identityReady && proposal == null && unlocked(this)
                            && !series.live(now,wall)
                            && (!uiOnly || (uiReadAssetPresent && !uiConsumed(this)))) {
                        series.arm(now,wall,requested);
                        status = "Ожидание задания MSI";
                    }
                }).create();
        dialog.show();
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setFilterTouchesWhenObscured(true);
    }

    private String savedOutcome(String run) {
        if (run == null || !run.matches("[a-f0-9]{16}")) return null;
        AtomicFile journal = new AtomicFile(new File(store(this), "session-outcome.json"));
        try (FileInputStream input = journal.openRead()) {
            byte[] bytes = readBounded(input,OUTCOME_LIMIT);
            JSONObject row = new JSONObject(new String(bytes, StandardCharsets.UTF_8));
            String event = row.getString("event");
            if (!run.equals(row.optString("run")) || !(event.equals("terminal") || event.equals("stopped")))
                return null;
            return Base64.encodeToString(bytes,Base64.NO_WRAP);
        } catch (IOException | JSONException missing) {
            return null;
        }
    }

    private static String usbStartProof(Intent intent) {
        String raw = intent.getStringExtra("mt013_start");
        String encoded = intent.getStringExtra("mt013_start_b64");
        if (encoded == null) return raw;
        if (raw != null || encoded.length() > 14_668 || !encoded.matches("[A-Za-z0-9_-]+")) return null;
        int flags = Base64.URL_SAFE | Base64.NO_PADDING | Base64.NO_WRAP;
        try {
            byte[] proof = Base64.decode(encoded, flags);
            if (proof.length > 11_000 || !encoded.equals(Base64.encodeToString(proof, flags))) return null;
            return new String(proof, StandardCharsets.UTF_8);
        } catch (IllegalArgumentException invalid) {
            return null;
        }
    }

    // Only a visible, unlocked lab accepts management requests. The system checks
    // the sender's permission. ADB never issues local consent or an MSI signature.
    private final BroadcastReceiver controller = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            setResult(1,"refused",null);
            if (!USB.equals(intent.getAction()) || !getPackageName().equals(intent.getPackage())
                    || !hasWindowFocus() || !unlocked(Lab.this)) return;
            String op = intent.getStringExtra("op");
            String run = intent.getStringExtra("mt013_run");
            long now = SystemClock.elapsedRealtime(), wall = System.currentTimeMillis();
            boolean armed = series.live(now,wall);
            if ("status".equals(op)) {
                if (!identityReady) setResult(2,"checking",null);
                else if (activeRun != null && activeRun.equals(run) && running && readiness != null)
                    setResult(0,"ready_" + readiness,null);
                else if (run != null && run.equals(listenerRun) && running)
                    setResult(0,"listening_" + phonePin,null);
                else {
                    String finished = !running && series.pending == null && run != null ? savedOutcome(run) : null;
                    if (finished != null) setResult(0,"terminal_" + finished,null);
                    else {
                        String prefix;
                        if (running || series.pending != null) prefix = "busy_";
                        else if (!armed) prefix = "consent_";
                        else if (series.purpose == UsbPurpose.CACHE_QUALIFICATION) prefix = "qualarmed_";
                        else if (series.purpose == UsbPurpose.UI_QUALIFICATION) prefix = "uiarmed_";
                        else prefix = "armed_";
                        setResult(0,prefix + phonePin,null);
                    }
                }
                return;
            }
            if ("refresh-readiness".equals(op) && running && readiness != null
                    && series.permitsRefresh(run,activeRun,listenerRun,now,wall)) {
                startService(new Intent(Lab.this,SessionService.class).setAction(CAMPAIGN_REFRESH)
                        .putExtra("usb_run",run));
                setResult(0,"submitted",null);
                return;
            }
            boolean start = ("start".equals(op) && series.purpose == UsbPurpose.SERIES)
                    || ("start-ui".equals(op) && series.purpose == UsbPurpose.UI_QUALIFICATION);
            if (start && armed && running && readiness != null
                    && activeRun != null && activeRun.equals(run)) {
                String token = usbStartProof(intent);
                if (token == null || token.isEmpty() || token.length() > 11_000) return;
                startService(new Intent(Lab.this,SessionService.class).setAction(CAMPAIGN_START)
                        .putExtra("mt013_start",token).putExtra("usb_run",run));
                setResult(0,"submitted",null);
                return;
            }
            if (!identityReady || !armed || running || proposal != null) return;
            try {
                UsbPurpose requested = "prepare-ui".equals(op) ? UsbPurpose.UI_QUALIFICATION
                        : "qualify-cache".equals(op) ? UsbPurpose.CACHE_QUALIFICATION : UsbPurpose.SERIES;
                boolean small = requested == UsbPurpose.CACHE_QUALIFICATION || "short".equals(op);
                if (!small && !"prepare".equals(op) && !"prepare-ui".equals(op)) return;
                if (requested == UsbPurpose.UI_QUALIFICATION
                        && (!uiReadAssetPresent || uiConsumed(Lab.this))) return;
                CampaignRequest request = small ? null : new CampaignRequest(intent);
                if (requested == UsbPurpose.UI_QUALIFICATION && (request == null || request.cache != 0))
                    return;
                Intent service = new Intent(Lab.this,SessionService.class)
                        .setAction(requested == UsbPurpose.UI_QUALIFICATION ? UI_QUALIFICATION
                                : requested == UsbPurpose.CACHE_QUALIFICATION ? CACHE_QUALIFICATION
                                : small ? SHORT : CAMPAIGN);
                if (request != null) request.into(service);
                if (!series.take(run,small ? null : request.scope,small ? 0 : request.expires,now,wall,requested)) return;
                service.putExtra("usb_run",run);
                startForegroundService(service);
                setResult(0,"submitted",null);
            } catch (IOException | RuntimeException invalid) {
                if (series.pending != null) series.revoke();
            }
        }
    };

    @Override protected void onResume() {
        super.onResume();
        registerReceiver(controller,new IntentFilter(USB),android.Manifest.permission.DUMP,null,
                Build.VERSION.SDK_INT >= 33 ? Context.RECEIVER_EXPORTED : 0);
    }

    @Override protected void onPause() {
        unregisterReceiver(controller);
        super.onPause();
    }

    @Override protected void onDestroy() {
        if (isFinishing()) series.revoke();
        super.onDestroy();
    }

    private void management(Intent intent) {
        if (intent == null) return;
        if (intent.hasExtra("mt013_start")) {
            String token = intent.getStringExtra("mt013_start");
            if (running && activeRun == null && token != null && token.length() <= 11_000) {
                startService(new Intent(this,SessionService.class).setAction(CAMPAIGN_START)
                        .putExtra("mt013_start",token));
            }
        } else if (intent.hasExtra("mt013_scope") && !running
                && !series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis())) {
            try {
                proposal = new CampaignRequest(intent);
                start.setText("Разрешить одну сессию MT01.3");
            } catch (IOException invalid) {
                status = "Некорректное назначение MT01.3.";
                proposal = null;
                start.setText("Разрешить одну сессию");
            }
        }
    }

    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        management(intent);
    }

    private TextView line(LinearLayout box, String text, int size) {
        TextView view = new TextView(this);
        view.setTextSize(size);
        view.setText(text);
        view.setPadding(0, 12, 0, 12);
        box.addView(view);
        return view;
    }

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        File directory = store(this);
        if (!directory.isDirectory() && !directory.mkdir()) {
            finish();
            return;
        }
        ScrollView scroll = new ScrollView(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(48, 52, 48, 60);
        scroll.addView(box);
        setContentView(scroll);
        line(box, "Kvalah · Memory Transfer", 24).setTypeface(Typeface.DEFAULT_BOLD);
        line(box, "Лабораторный узел S21", 19);
        line(box, "Выдача фрагментов только этому MSI в течение одной сессии до 15 минут. "
                + "До 96 МиБ в кэше. Нужны безлимитный Wi-Fi, внешнее питание, заряд от 50% "
                + "и температура батареи ниже 40 °C. При выключенном экране сессия может продолжаться. "
                + "Остановить её можно здесь или в уведомлении.", 16);
        line(box, "Отпечаток MSI\n" + Enrollment.PIN, 14);
        TextView pin = line(box, "Проверка устройства…", 14);
        pin.setTypeface(Typeface.MONOSPACE);
        start = new Button(this);
        start.setText("Разрешить одну сессию");
        start.setEnabled(false);
        box.addView(start);
        quota = new Button(this);
        quota.setText("Проверить квоту 256 КиБ");
        quota.setEnabled(false);
        box.addView(quota);
        Button off = new Button(this);
        off.setText("Остановить");
        box.addView(off);
        allowSeries = new Button(this);
        allowSeries.setText("Автозапуск с MSI · 4 часа");
        allowSeries.setEnabled(false);
        allowSeries.setFilterTouchesWhenObscured(true);
        allowSeries.setOnClickListener(v -> localSeriesConsent(UsbPurpose.SERIES));
        box.addView(allowSeries);
        allowQualification = new Button(this);
        allowQualification.setText("Автозапуск с MSI · одна проверка кэша");
        allowQualification.setEnabled(false);
        allowQualification.setFilterTouchesWhenObscured(true);
        allowQualification.setOnClickListener(v -> localSeriesConsent(UsbPurpose.CACHE_QUALIFICATION));
        box.addView(allowQualification);
        allowUiQualification = new Button(this);
        allowUiQualification.setText("Автозапуск с MSI · одна проверка интерфейса");
        allowUiQualification.setEnabled(false);
        allowUiQualification.setFilterTouchesWhenObscured(true);
        allowUiQualification.setOnClickListener(v -> localSeriesConsent(UsbPurpose.UI_QUALIFICATION));
        try (InputStream asset = getAssets().open(UI_READS)) {
            uiReadAssetPresent = asset.read() >= 0;
        } catch (IOException missing) {
            uiReadAssetPresent = false;
        }
        if (uiReadAssetPresent) box.addView(allowUiQualification);
        seriesState = line(box,READY,14);
        message = line(box, READY, 16);
        quotaMessage = line(box, "", 14);
        quotaMessage.setVisibility(android.view.View.GONE);
        if (!running && !series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis())) {
            AtomicFile journal = new AtomicFile(new File(directory, "session-outcome.json"));
            try {
                byte[] bytes = journal.readFully();
                if (bytes.length > OUTCOME_LIMIT) throw new IOException();
                JSONObject savedRun = new JSONObject(new String(bytes, StandardCharsets.UTF_8));
                JSONObject savedQuota = savedRun.optJSONObject("quota");
                if (savedQuota != null) quotaStatus = savedQuota.toString();
                String event = savedRun.getString("event");
                if (event.equals("terminal")) {
                    status = "Предыдущая сессия завершена";
                } else {
                    String code = savedRun.optString("native_reason");
                    if (code.isEmpty()) code = savedRun.optString("reason");
                    if (!code.matches("[a-z_]{1,48}")) code = "unknown";
                    status = "Предыдущая сессия · " + event + " · " + code
                            + " · " + savedRun.getInt("exit");
                }
            } catch (Exception absent) {
                // An absent or unreadable history grants no permission.
            }
        }
        off.setOnClickListener(v -> {
            series.revoke();
            if (running) startService(new Intent(this, SessionService.class).setAction(STOP));
            else status = "Автозапуск отозван";
        });
        start.setOnClickListener(v -> approve(proposal == null ? START : CAMPAIGN));
        quota.setOnClickListener(v -> approve(START_QUOTA));
        management(getIntent());
        new Thread(() -> {
            try {
                Process process = child(this, new File(directory, "identity.pk8").exists() ? "pin" : "init");
                String verified;
                try (BufferedReader reader = new BufferedReader(
                        new InputStreamReader(process.getInputStream(), StandardCharsets.UTF_8))) {
                    verified = reader.readLine();
                }
                if (process.waitFor() != 0 || verified == null || !verified.matches("[0-9a-f]{64}")) {
                    throw new IOException();
                }
                runOnUiThread(() -> {
                    pin.setText("Отпечаток S21\n" + verified);
                    phonePin = verified;
                    identityReady = true;
                });
            } catch (Exception unavailable) {
                runOnUiThread(() -> pin.setText("Исполнитель ARM64 недоступен"));
            }
        }, "mt01-identity").start();
    }

    private void approve(String action) {
        if (!identityReady || running || series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis())) return;
        try {
            status = "Ожидание запуска Kvalah";
            quotaStatus = "";
            Intent intent = new Intent(this, SessionService.class).setAction(action);
            if (CAMPAIGN.equals(action)) {
                if (proposal == null || proposal.expires <= System.currentTimeMillis()) return;
                proposal.into(intent);
            }
            startForegroundService(intent);
            start.setEnabled(false);
            quota.setEnabled(false);
        } catch (RuntimeException blocked) {
            status = "Android не разрешил запустить сессию.";
        }
    }

    @Override public void onStart() {
        super.onStart();
        ui.post(refresh);
    }

    @Override public void onStop() {
        ui.removeCallbacks(refresh);
        super.onStop();
    }

    // Android owns the AtomicFile lifecycle. The packaged Rust binary evaluates
    // each transition from the exact persisted bytes.
    private static final class TrafficBudget {
        private static final class Evaluation {
            final JSONObject reply;
            final String original;
            final long day;
            final long started;

            Evaluation(JSONObject reply, String original, long day, long started) {
                this.reply = reply;
                this.original = original;
                this.day = day;
                this.started = started;
            }
        }

        private static final class Persisted {
            final Evaluation evaluation;
            final String snapshot;
            final long time;

            Persisted(Evaluation evaluation, String snapshot) {
                this.evaluation = evaluation;
                this.snapshot = snapshot;
                time = SystemClock.elapsedRealtime();
            }

            JSONObject evidence() throws Exception {
                return new JSONObject().put("day", evaluation.day)
                        .put("started_ms", evaluation.started).put("durable_ms", time)
                        .put("before", evaluation.original == null ? JSONObject.NULL : evaluation.original)
                        .put("after", snapshot);
            }
        }

        private final Context context;
        private final AtomicFile journal;
        private JSONObject account;
        private long qaLimit;
        private Persisted reserved;
        private Persisted settled;
        private long reservationWallMs;
        private long requestedBytes;
        private boolean qaReservation;

        TrafficBudget(Context context) {
            this.context = context;
            journal = new AtomicFile(new File(store(context), "traffic-budget-v1.json"));
        }

        private String load() throws IOException {
            try (FileInputStream input = journal.openRead()) {
                return new String(readBounded(input,1024), StandardCharsets.UTF_8);
            } catch (FileNotFoundException absent) {
                if (journal.getBaseFile().exists()) throw absent;
                return null;
            }
        }

        private Evaluation exchange(JSONObject operation, String expected) throws Exception {
            long measuredAt = SystemClock.elapsedRealtime();
            String stored = load();
            long day = LocalDate.now().toEpochDay();
            byte[] request = new JSONObject()
                    .put("ledger_json",stored == null ? JSONObject.NULL : stored)
                    .put("day",day).put("operation",operation)
                    .toString().getBytes(StandardCharsets.UTF_8);
            Process calculator = child(context,"android-quota-account");
            try {
                try (java.io.OutputStream input = calculator.getOutputStream()) {
                    input.write(request);
                }
                if (!calculator.waitFor(2,TimeUnit.SECONDS) || calculator.exitValue() != 0) {
                    throw new IOException("traffic_budget");
                }
                JSONObject reply = new JSONObject(new String(
                        readBounded(calculator.getInputStream(),4096), StandardCharsets.UTF_8));
                qaLimit = reply.getLong("qa_limit");
                if (qaLimit <= 0) throw new IOException("traffic_budget");
                if ("reserved".equals(expected)) account = reply.optJSONObject("before");
                String result = reply.getString("result");
                if (result.equals(expected)) return new Evaluation(reply,stored,day,measuredAt);
                if ("denied".equals(result) && "traffic_quota".equals(reply.optString("error"))) {
                    throw new IOException("traffic_quota");
                }
                throw new IOException("traffic_budget");
            } catch (InterruptedException interrupted) {
                Thread.currentThread().interrupt();
                throw new IOException("traffic_budget",interrupted);
            } finally {
                if (calculator.isAlive()) calculator.destroyForcibly();
            }
        }

        private String commit(JSONObject next) throws Exception {
            byte[] raw = next.toString().getBytes(StandardCharsets.UTF_8);
            FileOutputStream output = journal.startWrite();
            try {
                output.write(raw);
                journal.finishWrite(output);
                byte[] persisted = journal.readFully();
                if (!java.util.Arrays.equals(persisted,raw)) {
                    throw new IOException("traffic_budget");
                }
                account = next;
                return new String(persisted, StandardCharsets.UTF_8);
            } catch (Exception failed) {
                journal.failWrite(output);
                throw failed;
            }
        }

        long reserve(boolean qa) throws Exception {
            return reserve(qa,0);
        }

        long available() throws Exception {
            return exchange(new JSONObject().put("kind","available")
                    .put("now_ms",System.currentTimeMillis()),"available").reply.getLong("bytes");
        }

        long reserve(boolean qa, long exact) throws Exception {
            long now = System.currentTimeMillis();
            Evaluation outcome = exchange(new JSONObject().put("kind","reserve")
                    .put("now_ms",now).put("qa",qa).put("exact",exact),"reserved");
            long bytes = outcome.reply.getLong("bytes");
            reserved = new Persisted(outcome,commit(outcome.reply.getJSONObject("ledger")));
            reservationWallMs = now;
            requestedBytes = exact;
            qaReservation = qa;
            return bytes;
        }

        void finish(long reservation, long measured, boolean qa) throws Exception {
            Evaluation outcome = exchange(new JSONObject().put("kind","finish")
                    .put("reservation",reservation).put("measured",measured).put("qa",qa),"finished");
            settled = new Persisted(outcome,commit(outcome.reply.getJSONObject("ledger")));
        }

        JSONObject primaryEvidence() throws Exception {
            if (reserved == null) return null;
            return new JSONObject().put("schema",1).put("qa",qaReservation)
                    .put("requested_bytes",requestedBytes).put("reserve_wall_ms",reservationWallMs)
                    .put("reserve",reserved.evidence())
                    .put("settlement",settled == null ? JSONObject.NULL : settled.evidence());
        }

        JSONObject qaReceipt(String event, String reason, long reservation, long measured) throws Exception {
            if (account == null) return null;
            return new JSONObject().put("event",event).put("reason",reason)
                    .put("limit",qaLimit).put("reserved",reservation)
                    .put("measured",measured < 0 ? JSONObject.NULL : measured)
                    .put("used",account.getLong("qa_used"))
                    .put("held",account.getBoolean("qa_held") ? account.getLong("held") : 0)
                    .put("daily_used",account.getLong("used")).put("day",account.getLong("day"));
        }
    }

    public static final class SessionService extends Service {
        private static final int NOTIFICATION = 1;
        private static final String CHANNEL = "mt01-transfer";
        private static final long LIMIT_MS = 900_000;
        private final Handler main = new Handler(Looper.getMainLooper());
        private final Handler watchdog = new Handler(Looper.getMainLooper());
        private ConnectivityManager connection;
        private PowerManager power;
        private Network wifi;
        private String local;
        private volatile Process endpoint;
        private Process stopSignalled;
        private volatile boolean closing;
        private volatile String last = "";
        private volatile boolean nativeTerminal;
        private TrafficBudget traffic;
        private boolean qa;
        private long reservation;
        private long wireBytes;
        private boolean duplicateWire;
        private volatile String nativeReason = "";
        private volatile JSONObject nativeWireReceipt;
        private volatile boolean ambiguousWireReceipt;
        private volatile String socketStage = "";
        private long commandWallMs;
        private String stopReason = "";
        private long started;
        private long lastHeartbeat;
        private int startId;
        private CampaignRequest campaign;
        private String campaignGeneration;
        private long campaignWire;
        private boolean observingCampaign;
        private boolean checkingStart;
        private boolean readyForStart;
        private boolean transferStarted;
        private boolean shortRead;
        private UsbPurpose usbPurpose;

        private String allowed(boolean initial) throws IOException {
            Network actual = connection.getActiveNetwork();
            NetworkCapabilities capability = actual == null ? null : connection.getNetworkCapabilities(actual);
            if (capability == null || !capability.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                    || capability.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)
                    || !capability.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                    || !capability.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                    || !capability.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_SUSPENDED)) {
                throw new IOException("wifi_unavailable");
            }
            LinkProperties properties = connection.getLinkProperties(actual);
            String ipv4 = null;
            if (properties != null) for (LinkAddress addr : properties.getLinkAddresses()) {
                if (addr.getAddress() instanceof Inet4Address && addr.getAddress().isSiteLocalAddress()) {
                    if (ipv4 != null) throw new IOException("ambiguous_wifi");
                    ipv4 = addr.getAddress().getHostAddress();
                }
            }
            if (ipv4 == null || (!initial && (!actual.equals(wifi) || !ipv4.equals(local)))) {
                throw new IOException("wifi_changed");
            }
            Intent battery = registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
            if (battery == null) throw new IOException("battery_unavailable");
            int temperature = battery.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, -1);
            int level = battery.getIntExtra(BatteryManager.EXTRA_LEVEL, -1);
            int scale = battery.getIntExtra(BatteryManager.EXTRA_SCALE, -1);
            int thermal = power.getCurrentThermalStatus();
            if (battery.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) == 0 || scale <= 0
                    || level < 0 || level * 2 < scale || power.isPowerSaveMode()) {
                throw new IOException("power");
            }
            if (temperature < 0 || temperature >= 400
                    || thermal < 0 || thermal >= PowerManager.THERMAL_STATUS_MODERATE) {
                throw new IOException("thermal");
            }
            android.app.ActivityManager.MemoryInfo memory = new android.app.ActivityManager.MemoryInfo();
            getSystemService(android.app.ActivityManager.class).getMemoryInfo(memory);
            if (memory.lowMemory || memory.availMem <= memory.threshold
                    || store(this).getUsableSpace() < (2L << 30)) {
                throw new IOException("capacity");
            }
            if (initial) {
                wifi = actual;
                local = ipv4;
            }
            return "Wi-Fi · " + local + " · " + (temperature / 10.0) + " °C · "
                + (100 * level / scale) + "%";
        }

        private final Runnable pulse = new Runnable() {
            @Override public void run() {
                if (closing) return;
                try {
                    if (SystemClock.elapsedRealtime() - started >= LIMIT_MS) {
                        requestStop("session_deadline");
                        return;
                    }
                    if (activeRun != null && !series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis())) {
                        requestStop("series_deadline");
                        return;
                    }
                    if (campaign != null && System.currentTimeMillis() >= campaign.expires) {
                        requestStop("campaign_deadline");
                        return;
                    }
                    String measured = allowed(false);
                    Process child = endpoint;
                    if (child != null && child.isAlive()) {
                        child.getOutputStream().write('+');
                        child.getOutputStream().flush();
                        lastHeartbeat = SystemClock.elapsedRealtime();
                    }
                    status = measured + "\n" + last;
                    watchdog.postDelayed(this, 700);
                } catch (IOException denied) {
                    String reason = denied.getMessage();
                    requestStop(reason != null && reason.matches("[a-z_]+") ? reason : "heartbeat_io");
                } catch (RuntimeException unavailable) {
                    requestStop("sensor_error");
                }
            }
        };

        private Notification notification() {
            NotificationManager manager = getSystemService(NotificationManager.class);
            manager.createNotificationChannel(new NotificationChannel(CHANNEL,
                    "Лабораторная передача памяти", NotificationManager.IMPORTANCE_LOW));
            PendingIntent show = PendingIntent.getActivity(this, 0, new Intent(this, Lab.class),
                    PendingIntent.FLAG_IMMUTABLE);
            PendingIntent cancel = PendingIntent.getService(this, 1, new Intent(this, SessionService.class)
                    .setAction(STOP), PendingIntent.FLAG_IMMUTABLE);
            Notification.Action stop = new Notification.Action.Builder(
                    Icon.createWithResource(this, android.R.drawable.ic_menu_close_clear_cancel),
                    "Остановить", cancel).build();
            return new Notification.Builder(this, CHANNEL)
                    .setContentTitle("Kvalah Memory Lab")
                    .setContentText("Разовая передача фрагментов по Wi-Fi")
                    .setSmallIcon(android.R.drawable.stat_sys_upload)
                    .setContentIntent(show)
                    .setOnlyAlertOnce(true)
                    .setOngoing(true)
                    .addAction(stop)
                    .build();
        }

        // A single atomic record contains counters and stop reasons only.
        private boolean record(String event, int exit) {
            AtomicFile journal = new AtomicFile(new File(store(this), "session-outcome.json"));
            FileOutputStream out = null;
            try {
                JSONObject row = new JSONObject().put("event", event)
                        .put("run", activeRun == null ? JSONObject.NULL : activeRun)
                        .put("command_wall_ms", commandWallMs)
                        .put("socket_stage", socketStage)
                        .put("native_wire_receipt", ambiguousWireReceipt || nativeWireReceipt == null
                                ? JSONObject.NULL : nativeWireReceipt)
                        .put("elapsed_realtime_ms", SystemClock.elapsedRealtime())
                        .put("started_ms", started).put("last_heartbeat_ms", lastHeartbeat)
                        .put("exit", exit).put("reason", stopReason).put("native_reason", nativeReason)
                        .put("wire_reserved", reservation).put("wire_measured",
                                duplicateWire || wireBytes < 0 ? JSONObject.NULL : wireBytes);
                JSONObject quota = qa && traffic != null
                        ? traffic.qaReceipt(event, stopReason, reservation, duplicateWire ? -1 : wireBytes) : null;
                if (quota != null) row.put("quota", quota);
                JSONObject primary = traffic == null ? null : traffic.primaryEvidence();
                if (primary != null) row.put("quota_primary", primary);
                byte[] bytes = row.toString().getBytes(StandardCharsets.UTF_8);
                if (bytes.length > OUTCOME_LIMIT) throw new IOException("session_outcome_bound");
                out = journal.startWrite();
                out.write(bytes);
                journal.finishWrite(out);
                out = null;
                if (!java.util.Arrays.equals(journal.readFully(),bytes)) {
                    throw new IOException("session_outcome_readback");
                }
                if (quota != null) quotaStatus = quota.toString();
                return true;
            } catch (Exception failed) {
                if (out != null) journal.failWrite(out);
                android.util.Log.w("KvalahMT01", "Could not persist session outcome");
                return false;
            }
        }

        private void requestStop(String reason) {
            series.revoke();
            readiness = null;
            if (closing) return;
            closing = true;
            stopReason = reason;
            watchdog.removeCallbacks(pulse);
            Process child = endpoint;
            if (child != null) stopEndpoint(child);
            status = "Остановка · " + reason;
            record("stop_requested", -1);
            if (campaign != null && !transferStarted) finishTransfer(-1);
        }

        private void stopEndpoint(Process child) {
            if (stopSignalled == child || endpoint != child || !child.isAlive()) return;
            stopSignalled = child;
            if (!"local_stop".equals(stopReason)) {
                child.destroyForcibly();
                return;
            }
            try {
                child.getOutputStream().write('-');
                child.getOutputStream().flush();
            } catch (IOException broken) {
                // The server may be writing its final meter after closing its input.
                // The bounded fallback below handles an unresponsive process.
            }
            watchdog.postDelayed(() -> {
                if (endpoint == child && child.isAlive()) child.destroyForcibly();
            }, 1_000);
        }

        private void runTransfer() {
            int code = -1;
            Process process = null;
            try {
                if (closing) return;
                String mode = usbPurpose == UsbPurpose.UI_QUALIFICATION ? "serve-ui-qualification"
                        : usbPurpose == UsbPurpose.CACHE_QUALIFICATION ? "serve-cache-qualification"
                        : shortRead ? "serve-short-read" : campaign == null ? "serve" : "serve-campaign";
                process = child(this, mode, local + ":45891",
                        Enrollment.PEER, Enrollment.PIN, Enrollment.CONTEXT, Long.toString(reservation));
                endpoint = process;
                if (closing) {
                    final Process launched = process;
                    main.post(() -> stopEndpoint(launched));
                }
                try (BufferedReader reader = new BufferedReader(
                        new InputStreamReader(process.getInputStream(), StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = reader.readLine()) != null) {
                        if (line.startsWith("{") && line.length() <= 4096) {
                            JSONObject observed = new JSONObject(line);
                            if (observed.has("native_wire_receipt")) {
                                ambiguousWireReceipt |= nativeWireReceipt != null;
                                nativeWireReceipt = observed.getJSONObject("native_wire_receipt");
                            } else if (observed.has("socket_stage")) {
                                socketStage = observed.getString("socket_stage");
                                listenerRun = !closing && "listening".equals(socketStage) ? activeRun : null;
                            } else if (observed.has("native_stop")) {
                                nativeReason = observed.getString("native_stop");
                            } else if (observed.optBoolean("wire_closed")) {
                                long rx = observed.getLong("wire_rx");
                                long tx = observed.getLong("wire_tx");
                                duplicateWire |= wireBytes >= 0 || rx < 0 || tx < 0
                                        || rx > reservation || tx > reservation - rx;
                                if (!duplicateWire) wireBytes = rx + tx;
                            } else if (observed.has("operations")) {
                                last = line;
                                nativeTerminal = observed.optBoolean("end");
                            }
                        }
                    }
                }
                code = process.waitFor();
            } catch (Exception failed) {
                if (process != null) {
                    process.destroyForcibly();
                    try { code = process.waitFor(); }
                    catch (InterruptedException interrupted) { Thread.currentThread().interrupt(); }
                }
            } finally {
                final int exit = code;
                main.post(() -> finishTransfer(exit));
            }
        }

        private void prepareShort(String run) throws Exception {
            // The first 15 S21 misses in the signed cold plan are the [1,2,3] probe.
            // Native code separately pins the exact ordered list before binding.
            JSONArray cold = new JSONArray(new String(readBounded(getAssets().open(
                    "mt013-reads-0.json"),48*1024),StandardCharsets.UTF_8));
            if (cold.length() != 449) throw new IOException("short_reads");
            JSONArray reads = new JSONArray();
            if (usbPurpose == UsbPurpose.CACHE_QUALIFICATION) {
                java.util.Set<String> unique = new java.util.LinkedHashSet<>();
                for (int i=0; i<15; ++i) unique.add(cold.getString(i));
                if (unique.size() != 12) throw new IOException("qualification_reads");
                for (String id: unique) reads.put(id);
            } else {
                for (int i=0; i<15; ++i) reads.put(cold.getString(i));
            }
            JSONObject grant = new JSONObject().put("run",run).put("reads",reads);
            if (usbPurpose == UsbPurpose.CACHE_QUALIFICATION) grant.put("role","s21").put("cache_qualification",1);
            byte[] raw = grant.toString().getBytes(StandardCharsets.UTF_8);
            writePrivate(this,shortGrantName(),raw);
        }

        private String shortGrantName() {
            if (usbPurpose == UsbPurpose.CACHE_QUALIFICATION) return QUALIFICATION_GRANT;
            return SHORT_GRANT;
        }

        private boolean uiQualification() {
            return usbPurpose == UsbPurpose.UI_QUALIFICATION;
        }

        private String armedFile() {
            return uiQualification() ? "mt013-ui-armed.json" : "mt013-armed.json";
        }

        private String startFile() {
            return uiQualification() ? "mt013-ui-start.json" : "mt013-start.json";
        }

        private void armCampaign(CampaignRequest request) throws Exception {
            boolean uiOnly = uiQualification();
            if (uiOnly && (request.cache != 0 || uiConsumed(this))) {
                throw new IOException("ui_qualification_unavailable");
            }
            String asset = uiOnly ? UI_READS : "mt013-reads-" + request.cache + ".json";
            JSONArray reads = new JSONArray(new String(readBounded(getAssets().open(asset),
                    uiOnly ? 8192 : 48 * 1024), StandardCharsets.UTF_8));
            int count = uiOnly ? UI_READ_COUNT : request.cache == 0 ? 449 : 114;
            if (reads.length() != count) throw new IOException("campaign_reads");
            campaignWire = uiOnly ? UI_WIRE_BOUND : (1L << 20) + (reads.length() + 1L) * 6656;
            long observedAt = System.currentTimeMillis();
            if (!unlocked(this)) throw new IOException("campaign_keyguard");
            allowed(false);
            long available = traffic.available();
            if (available < campaignWire) throw new IOException("traffic_quota");
            long token = new SecureRandom().nextLong();
            if (token == 0) throw new IOException("campaign_generation");
            JSONObject grant = new JSONObject().put("run",request.run).put("role","s21")
                    .put("reads",reads);
            if (uiOnly) grant.put("ui_qualification",UI_REGISTRATION);
            else grant.put("cache",request.cache);
            campaignGeneration = Long.toUnsignedString(token);
            JSONObject armed = new JSONObject().put("scope",request.scope).put("generation",campaignGeneration)
                    .put("grant",grant).put("expires_ms",request.expires).put("remaining_bytes",available);
            writePrivate(this,armedFile(),armed.toString().getBytes(StandardCharsets.UTF_8));
            observeCampaign(request,observedAt,available);
        }

        private void refreshCampaign(String run) {
            long observedAt = System.currentTimeMillis();
            if (!running || closing || campaign == null || observingCampaign || checkingStart || transferStarted
                    || observedAt >= campaign.expires || !series.permitsRefresh(
                            run,activeRun,listenerRun,SystemClock.elapsedRealtime(),observedAt)) return;
            try {
                if (!unlocked(this)) throw new IOException("campaign_keyguard");
                allowed(false);
                observeCampaign(campaign,observedAt,null);
            } catch (IOException denied) {
                requestStop("campaign_observation");
            }
        }

        private void observeCampaign(CampaignRequest request, long observedAt, Long initialAvailable) {
            final boolean uiOnly = uiQualification();
            final String generation = campaignGeneration;
            final long requiredWire = campaignWire;
            final TrafficBudget account = traffic;
            observingCampaign = true;
            readyForStart = false;
            readiness = null;
            new Thread(() -> {
                String signed = null;
                try {
                    long available = initialAvailable == null ? account.available() : initialAvailable;
                    if (available < requiredWire) throw new IOException("traffic_quota");
                    Process proof = child(this,uiOnly ? "ui-mobile-ready" : "campaign-mobile-ready",
                            generation,Long.toString(observedAt),Long.toString(available));
                    if (!proof.waitFor(5,TimeUnit.SECONDS)) {
                        proof.destroyForcibly();
                    } else if (proof.exitValue() == 0) {
                        String observed = new String(readBounded(proof.getInputStream(),4096),
                                StandardCharsets.UTF_8).trim();
                        new JSONObject(observed);
                        signed = observed;
                    }
                } catch (Exception failed) {
                    android.util.Log.w("KvalahMT01","Campaign observation refused");
                }
                final String observed = signed;
                main.post(() -> {
                    if (!running || closing || campaign != request) return;
                    observingCampaign = false;
                    if (observed == null || !unlocked(this) || (activeRun != null &&
                            !series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis()))) {
                        requestStop("campaign_observation");
                        return;
                    }
                    readyForStart = true;
                    status = uiOnly ? "Проверка интерфейса. Ожидание допуска MSI"
                            : "Согласие MT01.3 выдано. Ожидание допуска MSI";
                    if (initialAvailable != null) record("campaign_ready",-1);
                    if (activeRun == null) android.util.Log.i("KvalahMT013Ready",observed);
                    else readiness = Base64.encodeToString(observed.getBytes(StandardCharsets.UTF_8),Base64.NO_WRAP);
                });
            }, "mt013-observe").start();
        }

        private void startCampaign(String token) {
            if (!running || closing || !readyForStart || checkingStart || transferStarted || campaign == null ||
                    token == null || token.length() > 11_000) return;
            final CampaignRequest request = campaign;
            try {
                byte[] seal = Base64.decode(token,Base64.NO_WRAP);
                if (seal.length == 0 || seal.length > 8192 ||
                        !Base64.encodeToString(seal,Base64.NO_WRAP).equals(token)) {
                    throw new IOException("campaign_start_encoding");
                }
                writePrivate(this,startFile(),seal);
            } catch (IOException | IllegalArgumentException failed) {
                requestStop("campaign_start_encoding");
                return;
            }
            checkingStart = true;
            readiness = null;
            final boolean uiOnly = uiQualification();
            new Thread(() -> {
                boolean verified = false;
                try {
                    Process verifier = child(this,uiOnly ? "ui-mobile-check" : "campaign-mobile-check",
                            Enrollment.PIN,Long.toString(campaignWire));
                    if (verifier.waitFor(5,TimeUnit.SECONDS)) verified = verifier.exitValue() == 0;
                    else verifier.destroyForcibly();
                } catch (Exception failed) {
                    android.util.Log.w("KvalahMT01","Campaign start proof refused");
                }
                final boolean accepted = verified;
                main.post(() -> {
                    checkingStart = false;
                    if (!running || closing || campaign != request) return;
                    if (!accepted) {
                        requestStop("campaign_start_refused");
                        return;
                    }
                    try {
                        if (!unlocked(this) || (activeRun != null &&
                                !series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis()))) {
                            throw new IOException("campaign_keyguard");
                        }
                        allowed(false);
                        if (!connection.bindProcessToNetwork(wifi)) throw new IOException("wifi_binding");
                        reservation = traffic.reserve(false,campaignWire);
                        if (!record("started",-1)) {
                            wireBytes = 0;
                            requestStop("session_start_evidence");
                            return;
                        }
                        transferStarted = true;
                        new Thread(this::runTransfer,"mt013-transfer").start();
                    } catch (Exception refused) {
                        requestStop("campaign_start_admission");
                    }
                });
            }, "mt013-authorize").start();
        }

        private void finishTransfer(int exit) {
            endpoint = null;
            stopSignalled = null;
            watchdog.removeCallbacks(pulse);
            connection.bindProcessToNetwork(null);
            if (nativeReason.isEmpty()) {
                switch (exit) {
                    case 75: nativeReason = "heartbeat_pipe_closed"; break;
                    case 76: nativeReason = "heartbeat_stale"; break;
                    case 77: nativeReason = "native_deadline"; break;
                    default: break;
                }
            }
            if (reservation > 0) {
                try {
                    traffic.finish(reservation, duplicateWire ? -1 : wireBytes, qa);
                } catch (Exception failed) {
                    stopReason = "traffic_settlement";
                }
            }
            boolean clean = exit == 0 && !closing && nativeTerminal && wireBytes >= 0
                    && !duplicateWire && stopReason.isEmpty();
            if (!record(clean ? "terminal" : "stopped", exit)) {
                clean = false;
                stopReason = "session_outcome_evidence";
            }
            status = clean ? "Завершено\n" + last : "Остановлено, код " + exit
                    + (stopReason.isEmpty() ? "" : " · " + stopReason);
            if (!clean || usbPurpose != UsbPurpose.SERIES || (series.shortUsed && series.campaigns == 16)) series.revoke();
            if (shortRead) new AtomicFile(new File(store(this),shortGrantName())).delete();
            readiness = null;
            listenerRun = null;
            activeRun = null;
            if (campaign != null) {
                new AtomicFile(new File(store(this),armedFile())).delete();
                new AtomicFile(new File(store(this),startFile())).delete();
            }
            campaign = null;
            stopForeground(STOP_FOREGROUND_REMOVE);
            running = false;
            stopSelf(startId);
        }

        @Override public IBinder onBind(Intent intent) { return null; }

        @Override public int onStartCommand(Intent intent, int flags, int id) {
            startId = id;
            String action = intent == null ? null : intent.getAction();
            String usbRun = intent == null ? null : intent.getStringExtra("usb_run");
            if (CAMPAIGN_REFRESH.equals(action)) {
                if (!running) stopSelf(id);
                else refreshCampaign(usbRun);
                return START_NOT_STICKY;
            }
            if (CAMPAIGN_START.equals(action)) {
                if (!running) stopSelf(id);
                else if (java.util.Objects.equals(activeRun,usbRun)) startCampaign(intent.getStringExtra("mt013_start"));
                return START_NOT_STICKY;
            }
            if (STOP.equals(action)) {
                series.revoke();
                if (running) requestStop("local_stop"); else stopSelf(id);
                return START_NOT_STICKY;
            }
            if (!START.equals(action) && !START_QUOTA.equals(action) && !CAMPAIGN.equals(action)
                    && !SHORT.equals(action) && !CACHE_QUALIFICATION.equals(action)
                    && !UI_QUALIFICATION.equals(action)) {
                if (!running) stopSelf(id);
                return START_NOT_STICKY;
            }
            if (running) return START_NOT_STICKY;
            usbPurpose = UI_QUALIFICATION.equals(action) ? UsbPurpose.UI_QUALIFICATION
                    : CACHE_QUALIFICATION.equals(action) ? UsbPurpose.CACHE_QUALIFICATION : UsbPurpose.SERIES;
            shortRead = usbPurpose == UsbPurpose.CACHE_QUALIFICATION || SHORT.equals(action);
            if (shortRead || uiQualification() || usbRun != null) {
                if ((!shortRead && !uiQualification() && !CAMPAIGN.equals(action)) || !unlocked(this)
                        || (usbPurpose == UsbPurpose.UI_QUALIFICATION && uiConsumed(this))
                        || !series.accept(usbRun,SystemClock.elapsedRealtime(),System.currentTimeMillis(),usbPurpose)) {
                    series.revoke();
                    stopSelf(id);
                    return START_NOT_STICKY;
                }
                activeRun = usbRun;
            } else if (series.live(SystemClock.elapsedRealtime(),System.currentTimeMillis())) {
                stopSelf(id);
                return START_NOT_STICKY;
            }
            readiness = null;
            qa = START_QUOTA.equals(action);
            campaign = null;
            campaignGeneration = null;
            observingCampaign = false;
            checkingStart = false;
            readyForStart = false;
            transferStarted = false;
            traffic = null;
            closing = false;
            stopReason = "";
            nativeReason = "";
            nativeTerminal = false;
            nativeWireReceipt = null;
            ambiguousWireReceipt = false;
            socketStage = "";
            listenerRun = null;
            commandWallMs = System.currentTimeMillis();
            reservation = 0;
            wireBytes = -1;
            duplicateWire = false;
            last = "Ожидание MSI";
            started = SystemClock.elapsedRealtime();
            lastHeartbeat = 0;
            connection = getSystemService(ConnectivityManager.class);
            power = getSystemService(PowerManager.class);
            try {
                if (Build.VERSION.SDK_INT >= 34) startForeground(NOTIFICATION, notification(),
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC);
                else startForeground(NOTIFICATION, notification());
                String measured = allowed(true);
                traffic = new TrafficBudget(this);
                if (CAMPAIGN.equals(action) || uiQualification()) {
                    campaign = new CampaignRequest(intent);
                    if (usbRun != null && !usbRun.equals(campaign.run)) throw new IOException("campaign_run");
                    armCampaign(campaign);
                    running = true;
                    status = measured + "\nПроверка готовности MT01.3";
                    watchdog.post(pulse);
                    return START_NOT_STICKY;
                }
                if (shortRead) prepareShort(usbRun);
                if (!connection.bindProcessToNetwork(wifi)) throw new IOException("wifi_binding");
                try {
                    if (shortRead) reservation = traffic.reserve(false,(1L << 20)
                            + (usbPurpose == UsbPurpose.CACHE_QUALIFICATION ? 13L : 16L) * 6656);
                    else reservation = traffic.reserve(qa);
                } catch (IOException denied) {
                    throw new IOException("traffic_quota".equals(denied.getMessage())
                            ? "traffic_quota" : "traffic_budget", denied);
                } catch (Exception failed) {
                    throw new IOException("traffic_budget", failed);
                }
                running = true;
                status = measured + "\n" + last;
                if (!record("started",-1)) {
                    wireBytes = 0;
                    throw new IOException("session_start_evidence");
                }
                new Thread(this::runTransfer, "mt01-transfer").start();
                watchdog.post(pulse);
            } catch (IOException blocked) {
                stopReason = blocked.getMessage();
                finishTransfer(-1);
            } catch (Exception blocked) {
                stopReason = "foreground_or_telemetry_denied";
                finishTransfer(-1);
            }
            return START_NOT_STICKY;
        }

        @Override public void onTaskRemoved(Intent intent) {
            if (running) requestStop("task_removed");
        }

        @Override public void onDestroy() {
            if (running) requestStop("service_destroyed");
            super.onDestroy();
        }
    }
}
