package lab.kvalah.mt01;

import android.app.Activity;
import android.content.*;
import android.graphics.Typeface;
import android.net.*;
import android.os.Handler;
import android.os.Looper;
import android.os.BatteryManager;
import android.os.Bundle;
import android.os.PowerManager;
import android.view.*;
import android.widget.*;
import java.io.*;
import java.net.Inet4Address;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicBoolean;

/** No background service, analytics, external storage, discovery or cellular fallback. */
public final class Lab extends Activity {
    private final AtomicBoolean running = new AtomicBoolean();
    private volatile Process endpoint;
    private volatile boolean closing;
    private volatile String last = "";
    private TextView message;
    private Button start;
    private String service;
    private File home;
    private ConnectivityManager cm;
    private PowerManager power;
    private Network selected;
    private String local;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Runnable poll = new Runnable() {
        @Override public void run() {
            if (!running.get()) return;
            try {
                String stats = available(false);
                Process p = endpoint;
                if (p != null && p.isAlive()) {
                    p.getOutputStream().write('+');
                    p.getOutputStream().flush();
                }
                message.setText(stats + "\n" + last);
                handler.postDelayed(this, 700);
            } catch (Exception e) { stop("Допуск утрачен. Соединение закрыто."); }
        }
    };

    private TextView line(LinearLayout box, String value, int size) {
        TextView t = new TextView(this);
        t.setTextSize(size);
        t.setText(value);
        t.setPadding(0, 12, 0, 12);
        box.addView(t);
        return t;
    }

    private String available(boolean first) throws Exception {
        Network n = cm.getActiveNetwork();
        NetworkCapabilities c = n == null ? null : cm.getNetworkCapabilities(n);
        if (c == null || !c.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
            || c.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)
            || !c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
            || !c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            || !c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_SUSPENDED))
            throw new IOException("Wi-Fi");
        LinkProperties link = cm.getLinkProperties(n);
        String ip = null;
        if (link != null) for (LinkAddress a : link.getLinkAddresses()) {
            if (a.getAddress() instanceof Inet4Address && a.getAddress().isSiteLocalAddress()) {
                if (ip != null) throw new IOException("interface");
                ip = a.getAddress().getHostAddress();
            }
        }
        if (ip == null || (!first && (!n.equals(selected) || !ip.equals(local)))) throw new IOException("network changed");
        Intent bat = registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
        if (bat == null) throw new IOException("no battery telemetry");
        int temp = bat.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, -1);
        int level = bat.getIntExtra(BatteryManager.EXTRA_LEVEL, -1);
        int scale = bat.getIntExtra(BatteryManager.EXTRA_SCALE, -1);
        int state = power.getCurrentThermalStatus();
        if (bat.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) == 0 || scale <= 0 || level * 2 < scale
            || temp < 0 || temp >= 400 || state < 0 || state >= PowerManager.THERMAL_STATUS_MODERATE
            || power.isPowerSaveMode() || home.getUsableSpace() < (2L << 30)) throw new IOException("power");
        if (first) { selected = n; local = ip; }
        return "Wi-Fi · " + local + " · " + (temp / 10.0) + " °C · " + (100 * level / scale) + "%";
    }

    private Process child(String... args) throws IOException {
        String[] cmd = new String[args.length+1];
        cmd[0] = service;
        System.arraycopy(args, 0, cmd, 1, args.length);
        return new ProcessBuilder(cmd).directory(home).redirectErrorStream(true).start();
    }

    private void stop(String status) {
        closing = true;
        handler.removeCallbacks(poll);
        Process p = endpoint;
        if (p != null) p.destroyForcibly();
        if (message != null) message.setText(status);
    }

    private void session() {
        String result = "Сессия прервана";
        Process p = null;
        try {
            if (closing) return;
            p = child("serve", local + ":45891", Enrollment.PEER, Enrollment.PIN, Enrollment.CONTEXT);
            endpoint = p;
            if (closing) { p.destroyForcibly(); return; }
            try (BufferedReader reader = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = reader.readLine()) != null) {
                    if (line.startsWith("{") && line.length() < 320) last = line;
                }
            }
            int code = p.waitFor();
            result = code == 0 ? "Завершено\n" + last : "Остановлено, код " + code;
        } catch (Exception e) {
            if (p != null) p.destroyForcibly();
        } finally {
            endpoint = null;
            final String note = result;
            runOnUiThread(() -> {
                handler.removeCallbacks(poll);
                cm.bindProcessToNetwork(null);
                if (!closing) message.setText(note);
                running.set(false);
                start.setEnabled(true);
            });
        }
    }

    @Override public void onCreate(Bundle b) {
        super.onCreate(b);
        home = getNoBackupFilesDir();
        service = getApplicationInfo().nativeLibraryDir + "/libkvmt.so";
        cm = getSystemService(ConnectivityManager.class);
        power = getSystemService(PowerManager.class);
        ScrollView scroll = new ScrollView(this);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setPadding(48, 52, 48, 60);
        scroll.addView(box);
        setContentView(scroll);
        line(box, "Kvalah · Memory Transfer", 24).setTypeface(Typeface.DEFAULT_BOLD);
        line(box, "Лабораторный узел S21", 19);
        line(box, "Разрешить приём и выдачу фрагментов памяти только этому MSI на одну сессию до 15 минут. До 96 МиБ данных в закрытом кэше. Только безлимитный Wi-Fi при внешнем питании, заряде от 50% и температуре батареи ниже 40 °C. При блокировке экрана сессия может продолжаться.", 16);
        line(box, "Отпечаток MSI\n" + Enrollment.PIN, 14);
        TextView pin = line(box, "Проверка устройства…", 14);
        pin.setTypeface(Typeface.MONOSPACE);
        start = new Button(this);
        start.setText("Разрешить одну сессию");
        start.setEnabled(false);
        box.addView(start);
        Button off = new Button(this);
        off.setText("Остановить");
        box.addView(off);
        message = line(box, "Ожидание разрешения", 16);
        off.setOnClickListener(v -> stop("Остановка запрошена"));
        start.setOnClickListener(v -> {
            if (running.get()) return;
            try {
                String stats = available(true);
                if (!cm.bindProcessToNetwork(selected)) throw new IOException();
                message.setText(stats);
                closing = false;
                running.set(true);
                last = "Ожидание MSI";
                start.setEnabled(false);
                new Thread(this::session).start();
                handler.post(poll);
            } catch (Exception e) {
                message.setText("Нужны питание, свободная память, безопасная температура и подходящий Wi-Fi.");
            }
        });
        new Thread(() -> {
            try {
                Process p = child(new File(home, "identity.pk8").exists() ? "pin" : "init");
                BufferedReader reader = new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8));
                String fingerprint = reader.readLine();
                if (p.waitFor()!=0 || fingerprint==null || !fingerprint.matches("[0-9a-f]{64}")) throw new IOException();
                runOnUiThread(() -> {pin.setText("Отпечаток S21\n"+fingerprint); start.setEnabled(true);});
            } catch (Exception e) {
                runOnUiThread(() -> pin.setText("Исполнитель ARM64 недоступен"));
            }
        }).start();
    }
    @Override public void onDestroy() {
        stop("Выход");
        super.onDestroy();
    }
}
