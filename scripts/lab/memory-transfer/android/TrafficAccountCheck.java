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
        Lab.TrafficAccount book = new Lab.TrafficAccount();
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
        expect(ordinary == Lab.TrafficAccount.SESSION_BYTES, "ordinary sessions retain the previous ceiling");
        book.finish(TODAY, ordinary, 120, false);
        expect(book.qaUsed == limit && book.used == 419_400 + limit + 120, "ordinary settlement preserves QA");
    }

    private static void testDayRolloverAndUncertainCharge() throws IOException {
        Lab.TrafficAccount book = new Lab.TrafficAccount();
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
        Lab.TrafficAccount book = new Lab.TrafficAccount();
        long limit = book.reserve(TODAY, NOW, true);
        rejected(() -> book.finish(TODAY, limit, 400, false), "traffic_budget");
        rejected(() -> book.finish(TODAY, limit, -2, true), "traffic_budget");
        rejected(() -> book.finish(TODAY, limit, limit + 1, true), "traffic_budget");
        book.finish(TODAY, limit, 400, true);
        rejected(() -> book.finish(TODAY, limit, 400, true), "traffic_budget");
        expect(book.used == 400 && book.qaUsed == 400, "one settled transfer after rejected or repeated evidence");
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
