"""Public synthetic routing benchmark. The unit of resampling is a symptom family."""
from itertools import product

CODES = "ABCX"
ROUTES = [
    "wan disconnected|network cable severed|packet loss on uplink|router cannot start|host unreachable|wifi keeps dropping|gateway unreachable|DNS timeout|ethernet disconnected|network switch locked|modem is offline|dhcp lease failed",
    "disk quota reached|filesystem is read only|volume out of space|SSD failed|drive cannot mount|bad disk sector|storage exhausted|corrupt file system|drive read failure|partition table damaged|disk is full|no writable storage",
    "cooling fan stopped|thermal alarm|cpu overheating|coolant pump failure|fan speed zero|heat sink detached|hot battery|temperature above limit|cooling loop leaking|thermal throttling|processor too hot|radiator overheating",
    "no details available|report is empty|operator did not say|insufficient information|nothing specified|diagnosis unavailable|symptoms missing|unclear what happened|blank message|no incident description|unknown problem|missing error text",
    "name resolution failure|wireless connection intermittent|network adapter missing|all pings fail|access point down",
    "disk write protected|unable to read SSD|disk space exhausted|unmountable drive|RAID storage offline",
    "overheated power supply|excessive GPU heat|fan blades jammed|processor temperature critical|broken cooling pump",
    "no evidence supplied|waiting for details|issue unspecified|cause not reported|no useful observations",
    "cannot reach the internet|ethernet port not linking|wifi authentication failed|no response from DNS server|network traffic blocked|router no longer forwards packets|wireless signal gone|cannot obtain IP address",
    "no free blocks on disk|hard drive makes clicking sounds|storage pool degraded|read errors on flash drive|lost filesystem journal|disk controller malfunction|partition missing from SSD|file volume at capacity",
    "exhaust fan seized|CPU exceeds safe temperature|heat buildup inside case|ventilation blocked by dust|coolant temperature rising|GPU gets extremely hot|thermal shutdown triggered|chassis fans not spinning",
    "still gathering information|no log or description|details to follow|cannot describe symptoms|ticket has no body|no observations recorded|operator left this field blank|cause remains unspecified",
]
FRAMES = [
    ("Incident on {}", "Alert from {}", "Log for {}", "{} reports", "Fault at {}", "Ticket from {}"),
    ("Investigation at {}", "Event affecting {}", "Check {}"),
    ("Support request for {}", "Owner of {} writes", "Field report about {}", "Observed at {}"),
]
SITES = ("the office", "the lab", "the kiosk", "the studio", "site north", "station east")
ENDING = ("", " today", " after a restart", " last night")
HEADER = "Route to A (network), B (storage), C (thermal) or X (insufficient evidence). Reply with just the letter. "


def benchmark():
    records = []
    for split, (name, per) in enumerate((("train", 24), ("valid", 12), ("test", 16))):
        families = [r.split("|") for r in ROUTES[split*4:split*4+4]]
        assert len(set(map(len, families))) == 1
        patterns = list(product(FRAMES[split], SITES, ENDING))
        for i in range(per * len(families[0])):
            for k in range(4):
                label = (k+i) % 4
                f = i % len(families[0])
                symptom = families[label][f]
                frame, host, tail = patterns[(7*(f*per+i//len(families[0]))+11*f) % len(patterns)]
                records.append([name, symptom, HEADER+frame.format(host)+": "+symptom+tail+".", CODES[label]])
    for x in range(8):
        for y in range(6):
            records.append(["control", "addition", f"What is {x} + {y}? Give only the number.", str(x+y)])
            records.append(["control", "product", f"What is {x} times {y}? Give only the number.", str(x*y)])
    for pair in ("France Paris;Japan Tokyo;Spain Madrid;Italy Rome;Germany Berlin;Austria Vienna;"
                 "China Beijing;Poland Warsaw;Portugal Lisbon;Ireland Dublin;Greece Athens;Canada Ottawa;"
                 "Norway Oslo;Sweden Stockholm;Finland Helsinki;Denmark Copenhagen").split(";"):
        country, city = pair.split()
        records.append(["control", "geography", "Give only the capital of "+country+".", city])
    return records
