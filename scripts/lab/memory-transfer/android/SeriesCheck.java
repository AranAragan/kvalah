package lab.kvalah.mt01;

/** Runs without Android. A submitted slot is never refunded by retries. */
public final class SeriesCheck {
    private static int checks;
    private static void expect(boolean value) {
        if (!value) throw new AssertionError("check " + (checks + 1));
        checks++;
    }

    public static void main(String[] args) {
        Lab.Series s = new Lab.Series();
        long e = 11000, w = 20000000000L;
        String first = "0011223344556677";
        String scope = String.format("%064x",42);
        Lab.UsbPurpose cache = Lab.UsbPurpose.CACHE_QUALIFICATION;
        Lab.UsbPurpose ui = Lab.UsbPurpose.UI_QUALIFICATION;
        expect(!s.take(first,null,0,e,w));
        s.arm(e,w);
        expect(!s.take(first,"bad",w+10,e,w));
        expect(!s.take(first,scope,w-1,e,w));
        expect(!s.take(first,scope,w+900001,e,w));
        expect(!s.take("wrong",null,0,e,w));
        expect(s.take(first,null,0,e,w));
        expect(!s.accept("0011223344556678",e,w));
        expect(!s.take("0011223344556678",scope,w+500,e,w));
        expect(s.accept(first,e,w));
        expect(!s.accept(first,e,w));
        expect(!s.take("0011223344556678",null,0,e,w));
        expect(!s.take(first,scope,w+500,e,w));
        for (int i=0; i<16; i++) {
            String run = String.format("%016x",i);
            String token = String.format("%064x",i);
            expect(s.take(run,token,w+900000,e,w));
            expect(s.accept(run,e,w));
            expect(!s.take("1111222233334444",token,w+30,e,w));
            expect(!s.take(run,scope,w+30,e,w));
        }
        expect(!s.take("0011223344556678",scope,w+500,e,w));
        s.revoke();
        expect(!s.live(e,w));
        s.arm(e,w);
        expect(s.take(first,null,0,e,w));
        s.revoke();
        expect(!s.accept(first,e,w));
        s.arm(e,w);
        expect(!s.live(e+Lab.Series.WINDOW_MS,w+1));
        s.arm(e,w);
        expect(!s.live(e+1,w+Lab.Series.WINDOW_MS));
        s.arm(e,w);
        expect(!s.live(e+250,w-1000));
        s.arm(e,w);
        expect(!s.take(first,null,0,e+Lab.Series.WINDOW_MS-200,w));
        expect(!s.take(first,scope,w+500,e+Lab.Series.WINDOW_MS-200,w));
        expect(!new Lab.Series().live(e,w));
        s.revoke();
        s.arm(e,w,cache);
        expect(!s.take(first,scope,w+900000,e,w));
        expect(!s.take(first,null,0,e,w));
        expect(!s.take(first,scope,w+900000,e,w,cache));
        expect(!s.take(first,null,0,e,w,ui));
        expect(s.take(first,null,0,e,w,cache));
        expect(!s.accept(first,e,w));
        expect(!s.accept(first,e,w,ui));
        expect(s.accept(first,e,w,cache));
        expect(!s.take("0011223344556678",null,0,e,w,cache));
        s.revoke();
        expect(!s.accept(first,e,w,cache));
        s.arm(e,w);
        expect(!s.take(first,null,0,e,w,cache));
        expect(!s.take(first,null,0,e,w,ui));
        expect(s.take(first,null,0,e,w));
        s.revoke();
        s.arm(e,w,ui);
        expect(!s.take(first,null,0,e,w));
        expect(!s.take(first,null,0,e,w,cache));
        expect(!s.take(first,null,0,e,w,ui));
        expect(!s.take(first,scope,w+900001,e,w,ui));
        expect(!s.take(first,scope,w,e,w,ui));
        expect(!s.take("0000000000000000",scope,w+900000,e,w,ui));
        expect(s.take(first,scope,w+900000,e,w,ui));
        expect(!s.permitsRefresh(first,first,null,e,w));
        expect(!s.accept(first,e,w,cache));
        expect(s.accept(first,e,w,ui));
        expect(s.permitsRefresh(first,first,null,e,w));
        expect(s.permitsRefresh(first,first,null,e+6000,w+6000));
        expect(!s.permitsRefresh("0011223344556678",first,null,e,w));
        expect(!s.permitsRefresh(first,null,null,e,w));
        expect(!s.permitsRefresh(first,first,first,e,w));
        expect(s.campaigns == 0 && s.shortUsed && s.pending == null);
        expect(!s.take("0011223344556678","a".repeat(64),w+900000,e,w,ui));
        s.revoke();
        expect(!s.permitsRefresh(first,first,null,e,w));
        expect(!s.accept(first,e,w,ui));
        System.out.println("Series checks passed: " + checks);
    }
}
