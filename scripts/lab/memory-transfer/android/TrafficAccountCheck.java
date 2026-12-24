package lab.kvalah.mt01;

import java.io.IOException;

/** Runs on the host JVM using the Android SDK only for compilation. */
public final class TrafficAccountCheck {
    private static final long TODAY = 20_804;
    private static final long NOW = 1_800_000;
    private static int checks;

    public static void main(String[] args) throws IOException {
        testQuotaAndOrdinaryAccounting();
        testDayRolloverAndUncertainCharge();
        testSettlementScope();
        System.out.println("TrafficAccount: " + checks + " checks passed");
    }

    private static void testQuotaAndOrdinaryAccounting() throws IOException {
        TrafficAccount book = new TrafficAccount();
        book.day = TODAY;
        book.used = 419_400;
        book.validate();
        long limit = book.reserve(TODAY, NOW, true);
        expect(limit == 262_144, "a separate QA ceiling preserves the prior debit");
        expect(book.used == 419_400 + limit && book.qaUsed == limit, "one overall debit");
        rejected(() -> book.reserve(TODAY, NOW + 100, false), "traffic_budget");
        book.finish(TODAY, limit, 262_144, true);
        expect(book.held == 0 && !book.qaHeld, "confirmed terminal clears just the active reservation");
        rejected(() -> book.reserve(TODAY, NOW + 400, true), "traffic_quota");
        expect(book.used == 419_400 + limit && book.qaUsed == limit, "refusal changes neither debit");
        long ordinary = book.reserve(TODAY, NOW + 450, false);
        expect(ordinary == TrafficAccount.SESSION_BYTES, "ordinary sessions retain the previous ceiling");
        book.finish(TODAY, ordinary, 120, false);
        expect(book.qaUsed == limit && book.used == 419_400 + limit + 120, "ordinary settlement preserves QA");
    }

    private static void testDayRolloverAndUncertainCharge() throws IOException {
        TrafficAccount book = new TrafficAccount();
        long limit = book.reserve(TODAY, NOW, true);
        rejected(() -> book.reserve(TODAY - 1, NOW + 901_000, true), "traffic_budget");
        rejected(() -> book.reserve(TODAY + 1, NOW + 901_000, true), "traffic_quota");
        expect(book.held == limit && book.qaUsed == limit, "an uncertain prior day's reservation is retained");
        book.finish(TODAY + 1, limit, -1, true);
        expect(book.used == limit && book.qaUsed == limit, "an absent closed meter charges the upper bound");
        long next = book.reserve(TODAY + 2, NOW + 902_000, true);
        expect(next == limit, "only the next validated day with no pending reservation starts a fresh QA allowance");
    }

    private static void testSettlementScope() throws IOException {
        TrafficAccount book = new TrafficAccount();
        long limit = book.reserve(TODAY, NOW, true);
        rejected(() -> book.finish(TODAY, limit, 400, false), "traffic_budget");
        rejected(() -> book.finish(TODAY, limit, -2, true), "traffic_budget");
        rejected(() -> book.finish(TODAY, limit, limit + 1, true), "traffic_budget");
        book.finish(TODAY, limit, 400, true);
        rejected(() -> book.finish(TODAY, limit, 400, true), "traffic_budget");
        expect(book.used == 400 && book.qaUsed == 400, "one settled transfer after rejected or repeated evidence");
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

        private long available(long today, long now, boolean qa) throws IOException {
            if (held > 0 && now < deadline) throw new IOException("traffic_budget");
            roll(today);
            long available = Math.min(SESSION_BYTES, DAILY_BYTES - used);
            if (qa) available = Math.min(available, QA_BYTES - qaUsed);
            if (available <= 0) throw new IOException("traffic_quota");
            return available;
        }

        long reserve(long today, long now, boolean qa) throws IOException {
            return reserve(today,now,qa,0);
        }

        long reserve(long today, long now, boolean qa, long exact) throws IOException {
            long available = available(today,now,qa);
            if (exact < 0 || exact > available) throw new IOException("traffic_quota");
            held = exact == 0 ? available : exact;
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

    private interface Action {
        void run() throws IOException;
    }

    private static void rejected(Action term, String code) {
        try {
            term.run();
            throw new AssertionError("expected denial " + code);
        } catch (IOException error) {
            expect(code.equals(error.getMessage()), "expected denial " + code);
        }
    }

    private static void expect(boolean value, String label) {
        if (!value) throw new AssertionError(label);
        checks++;
    }
}
