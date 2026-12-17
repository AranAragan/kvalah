package lab.kvalah.mt01;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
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
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.ScrollView;
import android.widget.TextView;
import java.io.BufferedReader;
import java.io.File;
import java.io.FileOutputStream;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStreamReader;
import java.net.Inet4Address;
import java.nio.charset.StandardCharsets;
import java.time.LocalDate;
import org.json.JSONObject;

/** One owner-approved, finite LAN transfer. No automatic restart. */
public final class Lab extends Activity {
    private static final String START = "lab.kvalah.mt01.START";
    private static final String START_QUOTA = "lab.kvalah.mt01.START_QUOTA";
    private static final String STOP = "lab.kvalah.mt01.STOP";
    private static final String READY = "Согласие нужно для каждой сессии";
    private static volatile String status = READY;
    private static volatile String quotaStatus = "";
    private static volatile boolean running;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private TextView message;
    private Button start;
    private Button quota;
    private TextView quotaMessage;
    private boolean identityReady;
    private final Runnable refresh = new Runnable() {
        @Override public void run() {
            message.setText(status);
            start.setEnabled(identityReady && !running);
            quota.setEnabled(identityReady && !running);
            quotaMessage.setText(quotaStatus);
            quotaMessage.setVisibility(quotaStatus.isEmpty() ? android.view.View.GONE : android.view.View.VISIBLE);
            ui.postDelayed(this, 300);
        }
    };

    private static File store(Context context) {
        return context.getNoBackupFilesDir();
    }

    private static Process child(Context context, String... args) throws IOException {
        String[] cmd = new String[args.length + 1];
        cmd[0] = new File(context.getApplicationInfo().nativeLibraryDir, "libkvmt.so").getPath();
        System.arraycopy(args, 0, cmd, 1, args.length);
        return new ProcessBuilder(cmd).directory(store(context)).redirectErrorStream(true).start();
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
        message = line(box, READY, 16);
        quotaMessage = line(box, "", 14);
        quotaMessage.setVisibility(android.view.View.GONE);
        if (!running && status.equals(READY)) {
            AtomicFile journal = new AtomicFile(new File(directory, "session-outcome.json"));
            try {
                byte[] bytes = journal.readFully();
                if (bytes.length > 2048) throw new IOException();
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
            if (running) startService(new Intent(this, SessionService.class).setAction(STOP));
        });
        start.setOnClickListener(v -> approve(START));
        quota.setOnClickListener(v -> approve(START_QUOTA));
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
                    identityReady = true;
                });
            } catch (Exception unavailable) {
                runOnUiThread(() -> pin.setText("Исполнитель ARM64 недоступен"));
            }
        }, "mt01-identity").start();
    }

    private void approve(String action) {
        if (!identityReady || running) return;
        try {
            status = "Ожидание запуска Kvalah";
            quotaStatus = "";
            startForegroundService(new Intent(this, SessionService.class).setAction(action));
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

    // Physical QA has a smaller ceiling inside the same daily budget. A
    // byte recorded by QA still spends the ordinary allowance exactly once.
    static final class TrafficAccount {
        static final long DAILY_BYTES = 1_024_000_000L;
        static final long SESSION_BYTES = (1L << 20) + (65_536L * (2 * 3_072 + 512));
        static final long QA_BYTES = 262_144;
        private static final long SESSION_MS = 900_000;
        long day;
        long used;
        long held;
        long deadline;
        long qaUsed;
        boolean qaHeld;

        void validate() throws IOException {
            if (day <= 0 || used < 0 || used > DAILY_BYTES || held < 0 || held > used
                    || qaUsed < 0 || qaUsed > QA_BYTES || qaUsed > used
                    || (held == 0 && (deadline != 0 || qaHeld))
                    || (held > 0 && deadline <= 0) || (qaHeld && held > qaUsed)) {
                throw new IOException("traffic_budget");
            }
        }

        private void roll(long today) throws IOException {
            if (today < day) throw new IOException("traffic_budget");
            if (today > day) {
                day = today;
                used = held;
                qaUsed = qaHeld ? held : 0;
            }
        }

        long reserve(long today, long now, boolean qa) throws IOException {
            if (held > 0 && now < deadline) throw new IOException("traffic_budget");
            roll(today);
            long available = Math.min(SESSION_BYTES, DAILY_BYTES - used);
            if (qa) available = Math.min(available, QA_BYTES - qaUsed);
            if (available <= 0) throw new IOException("traffic_quota");
            held = available;
            qaHeld = qa;
            deadline = now + SESSION_MS;
            used += held;
            if (qa) qaUsed += held;
            validate();
            return held;
        }

        void finish(long today, long reservation, long measured, boolean qa) throws IOException {
            if (held == 0 || held != reservation || qaHeld != qa || measured < -1 || measured > held) {
                throw new IOException("traffic_budget");
            }
            roll(today);
            if (measured >= 0) {
                used -= held - measured;
                if (qa) qaUsed -= held - measured;
            }
            held = deadline = 0;
            qaHeld = false;
            validate();
        }
    }

    // The service keeps a precharged bound across process or pipe loss.
    private static final class TrafficBudget {
        private final AtomicFile journal;
        private TrafficAccount account;

        TrafficBudget(Context context) {
            journal = new AtomicFile(new File(store(context), "traffic-budget-v1.json"));
        }

        private TrafficAccount load() throws Exception {
            TrafficAccount result = new TrafficAccount();
            try {
                byte[] raw = journal.readFully();
                if (raw.length > 1024) throw new IOException("traffic_budget");
                JSONObject row = new JSONObject(new String(raw, StandardCharsets.UTF_8));
                result.day = row.getLong("day");
                result.used = row.getLong("used");
                result.held = row.getLong("held");
                result.deadline = row.getLong("deadline");
                if (row.has("qa_used") != row.has("qa_held")) throw new IOException("traffic_budget");
                if (row.has("qa_used")) result.qaUsed = row.getLong("qa_used");
                if (row.has("qa_held")) result.qaHeld = row.getBoolean("qa_held");
                result.validate();
            } catch (FileNotFoundException absent) {
                if (journal.getBaseFile().exists()) throw absent;
            }
            return result;
        }

        private void commit(TrafficAccount next) throws Exception {
            byte[] raw = new JSONObject().put("day", next.day).put("used", next.used)
                    .put("held", next.held).put("deadline", next.deadline)
                    .put("qa_used", next.qaUsed).put("qa_held", next.qaHeld)
                    .toString().getBytes(StandardCharsets.UTF_8);
            FileOutputStream output = journal.startWrite();
            try {
                output.write(raw);
                journal.finishWrite(output);
                if (!java.util.Arrays.equals(journal.readFully(), raw)) {
                    throw new IOException("traffic_budget");
                }
                account = next;
            } catch (Exception failed) {
                journal.failWrite(output);
                throw failed;
            }
        }

        long reserve(boolean qa) throws Exception {
            account = load();
            TrafficAccount next = load();
            long held = next.reserve(LocalDate.now().toEpochDay(), System.currentTimeMillis(), qa);
            commit(next);
            return held;
        }

        void finish(long reservation, long measured, boolean qa) throws Exception {
            TrafficAccount next = load();
            next.finish(LocalDate.now().toEpochDay(), reservation, measured, qa);
            commit(next);
        }

        JSONObject qaReceipt(String event, String reason, long reservation, long measured) throws Exception {
            if (account == null) return null;
            return new JSONObject().put("event", event).put("reason", reason)
                    .put("limit", TrafficAccount.QA_BYTES).put("reserved", reservation)
                    .put("measured", measured < 0 ? JSONObject.NULL : measured)
                    .put("used", account.qaUsed).put("held", account.qaHeld ? account.held : 0)
                    .put("daily_used", account.used).put("day", account.day);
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
        private String stopReason = "";
        private long started;
        private long lastHeartbeat;
        private int startId;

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
        private void record(String event, int exit) {
            AtomicFile journal = new AtomicFile(new File(store(this), "session-outcome.json"));
            FileOutputStream out = null;
            try {
                JSONObject row = new JSONObject().put("event", event)
                        .put("elapsed_realtime_ms", SystemClock.elapsedRealtime())
                        .put("started_ms", started).put("last_heartbeat_ms", lastHeartbeat)
                        .put("exit", exit).put("reason", stopReason).put("native_reason", nativeReason)
                        .put("wire_reserved", reservation).put("wire_measured",
                                duplicateWire || wireBytes < 0 ? JSONObject.NULL : wireBytes);
                JSONObject quota = qa && traffic != null
                        ? traffic.qaReceipt(event, stopReason, reservation, duplicateWire ? -1 : wireBytes) : null;
                if (quota != null) row.put("quota", quota);
                out = journal.startWrite();
                out.write(row.toString().getBytes(StandardCharsets.UTF_8));
                journal.finishWrite(out);
                if (quota != null) quotaStatus = quota.toString();
            } catch (Exception failed) {
                if (out != null) journal.failWrite(out);
                android.util.Log.w("KvalahMT01", "Could not persist session outcome");
            }
        }

        private void requestStop(String reason) {
            if (closing) return;
            closing = true;
            stopReason = reason;
            watchdog.removeCallbacks(pulse);
            Process child = endpoint;
            if (child != null) stopEndpoint(child);
            status = "Остановка · " + reason;
            record("stop_requested", -1);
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
                process = child(this, "serve", local + ":45891",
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
                        if (line.startsWith("{") && line.length() < 320) {
                            JSONObject observed = new JSONObject(line);
                            if (observed.has("native_stop")) {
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
            status = clean ? "Завершено\n" + last : "Остановлено, код " + exit
                    + (stopReason.isEmpty() ? "" : " · " + stopReason);
            record(clean ? "terminal" : "stopped", exit);
            stopForeground(STOP_FOREGROUND_REMOVE);
            running = false;
            stopSelf(startId);
        }

        @Override public IBinder onBind(Intent intent) { return null; }

        @Override public int onStartCommand(Intent intent, int flags, int id) {
            startId = id;
            String action = intent == null ? null : intent.getAction();
            if (STOP.equals(action)) {
                if (running) requestStop("local_stop"); else stopSelf(id);
                return START_NOT_STICKY;
            }
            if (!START.equals(action) && !START_QUOTA.equals(action)) {
                if (!running) stopSelf(id);
                return START_NOT_STICKY;
            }
            if (running) return START_NOT_STICKY;
            qa = START_QUOTA.equals(action);
            traffic = null;
            closing = false;
            stopReason = "";
            nativeReason = "";
            nativeTerminal = false;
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
                if (!connection.bindProcessToNetwork(wifi)) throw new IOException("wifi_binding");
                traffic = new TrafficBudget(this);
                try {
                    reservation = traffic.reserve(qa);
                } catch (IOException denied) {
                    throw new IOException("traffic_quota".equals(denied.getMessage())
                            ? "traffic_quota" : "traffic_budget", denied);
                } catch (Exception failed) {
                    throw new IOException("traffic_budget", failed);
                }
                running = true;
                status = measured + "\n" + last;
                record("started", -1);
                new Thread(this::runTransfer, "mt01-transfer").start();
                watchdog.post(pulse);
            } catch (IOException blocked) {
                stopReason = blocked.getMessage();
                finishTransfer(-1);
            } catch (RuntimeException blocked) {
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
