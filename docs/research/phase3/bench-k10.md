# Fáze 3: benchmarky Z1–Z8 (K10)

Stav: hotovo · datum: 2026-11-30 · plán: [12.2](../../plan/phase3.md#122-benchmarky)

## 1. Stroj

Jeden běh na sdíleném a zatíženém stroji (load average 25–65 po celou dobu měření, jiné buildy a testy souběžně), takže ocasy (p99, p99,9) jsou horní odhad a mezi běhy se liší i dvojnásobně:

- Intel Core Ultra 7 265K (20 vláken), 62 GiB RAM, CachyOS, jádro 7.3.6, rustc 1.99.0, profil `release`;
- NVMe KINGSTON SKC3000D2048G (spotřebitelský, **bez PLP**), btrfs (`/home`, s CoW); `/tmp` je tmpfs.

Binárka `bench` zakládá uzly v `tempfile::tempdir()`, tedy v `$TMPDIR`. Na tomto stroji je to tmpfs, kde `fdatasync` nic nestojí. Proto hlavní tabulka níže pochází z běhu s `TMPDIR` na btrfs (`target/bench-tmp`), běh na tmpfs je pro srovnání. Crate bench `acceptlog` zapisuje do `CARGO_TARGET_TMPDIR`, tedy na btrfs.

## 2. Jak spustit

```
cargo build --release --locked -p musubi-syncd -p musubi-testkit --bins
TMPDIR=<adresář na disku> target/release/bench --only Z1,Z2,Z3,Z4,Z7,Z8   # --smoke: malé, Z3 a Z8 vynechá
cargo bench --locked -p musubi-store-sqlite --features crash-points --bench acceptlog   # MUSUBI_BENCH_SMOKE=1: desetina; na konci -- fold: jen zkracování WAL zavřených outboxů, jinak se nepouští
cargo test -p musubi-engine --release --locked --test read_path z6 -- --ignored --nocapture
cargo test -p musubi-store-sqlite --release --locked --lib z6_worst_tail_scan -- --nocapture
```

Kód: `crates/musubi-testkit/src/bin/bench/writes.rs` (Z1–Z4, Z7, Z8 přes HTTP proti `musubi-syncd`), `crates/musubi-store-sqlite/benches/acceptlog.rs` (Z1, Z4, Z5, start Z6 přímo nad accept logem), `crates/musubi-engine/tests/cases/k3.rs` (`z6_replay_of_a_full_overlay`), `crates/musubi-store-sqlite/src/acceptlog/tail_scan.rs` (`z6_worst_tail_scan`). Falešné servery mají deterministický rozptyl odezvy (`google::Config::jitter`, `DavConfig::jitter`). Mezi vzorky Z2 a Z7 je 500 ms klidu, aby zápis nestál ve frontě za ozvěnou předchozího.

CI: `bench-smoke` na PR spouští `bench --smoke` (Z1, Z2, Z4, Z7 se strážcem ×10) a `acceptlog` v malém; nightly plnou `bench` a nově i plný `acceptlog`.

## 3. Výsledky

### Přes HTTP (`bench`, uzel na btrfs)

| # | Co | p50 | p99 | p99,9 | Rozpočet | |
| --- | --- | --- | --- | --- | --- | --- |
| Z1 | přijetí → `202`, 1 tenant, se `Sent`/`Outcome` (2000) | 1,9 ms | 20,1 ms | 30,9 ms | jen hlásí | — |
| Z1 | totéž, 16 tenantů | 5,6 ms | 27,9 ms | 44,5 ms | jen hlásí | — |
| Z1 | během importu téhož tenanta (20 000 událostí) | 3,3 ms | 21,2 ms | 46,7 ms | jen hlásí | — |
| Z2 | `POST` → `synced`, falešný Google 150 ± 50 ms (100) | **164,0 ms** | p95 **223,0 ms** | | medián < 400 ms, p95 < 1 s | **splněno** |
| Z2 | totéž, falešný DAV 150 ± 50 ms (100) | **331,7 ms** | p95 **425,9 ms** | | medián < 400 ms, p95 < 1 s | **splněno** |
| Z3 | `202` → promítnuto, v klidu (300) | 0,6 ms | 11,0 ms | 19,0 ms | hlásí | — |
| Z3 | totéž během importu (300) | 0,5 ms | 15,0 ms | 38,1 ms | hlásí | — |
| Z4 | přijetí, řídký provoz 1–20 ms (300) | 2,9 ms | 17,5 ms | 28,1 ms | hlásí | — |
| Z7 | `POST` → `synced`, falešný Google bez odezvy (200) | 22,2 ms | **67,7 ms** | | p99 < 20 ms | **nesplněno** (s Pacerem), viz 4.1 |
| Z8 | `412` → čtení → sloučení → znovu (50, všechny s `412`) | 409,1 ms | 516,5 ms | | hlásí | 3,0 požadavku na konflikt (s Pacerem), viz 4.2 |

Pro srovnání tentýž běh s uzlem na tmpfs: Z1 p99 3,1 / 4,9 / 4,9 ms; Z2 Google medián 149,2 ms, p95 207,4 ms; DAV medián 304,1 ms, p95 385,2 ms; Z3 p99 3,3 / 3,0 ms; Z4 p99 21,0 ms; Z7 p50 4,7 ms, p99 101,7 ms; Z8 p50 405,3 ms. Rozdíl Z1 a Z3 mezi tmpfs a btrfs je cena `fdatasync` na tomto disku.

**Z2 (brána fáze 3): splněno** u Googlu i DAV, na tmpfs i btrfs. (Platí pro tehdejší znění Z2, celkový čas proti 150 ± 50 ms. Z2 teď měří režii jádra s odezvami podle K11, plán 12.2 a `live-k11.md` 10.7.) DAV potřebuje na jeden zápis dva požadavky (`PUT` a čtení zpět), proto zhruba dvojnásobek.

### Nad accept logem (`acceptlog`, btrfs, plná velikost)

| # | Co | Výsledek |
| --- | --- | --- |
| Z1 | 1 tenant, 20 000 přijetí | p50 1,12 ms, p99 11,00 ms, p99,9 20,03 ms; 1,0 příkazu na `fdatasync` dávky |
| Z1 | 16 tenantů, 20 000 přijetí | p50 2,49 ms, p99 16,51 ms, p99,9 24,74 ms; 8,0 příkazu na `fdatasync` |
| Z4 | řídký provoz 1–20 ms, 300 přijetí | p50 1,82 ms, p99 11,98 ms, p99,9 21,45 ms |
| Z5 | segmenty 64 MiB (bez rotace), 10 000 přijetí po 4 KiB | p50 1,16 ms, p99 9,88 ms, p99,9 16,99 ms; 1 segment |
| Z5 | segmenty 1 MiB, 10 000 přijetí po 4 KiB | p50 1,19 ms, p99 10,38 ms, p99,9 17,38 ms; 42 segmentů, 40 smazaných |
| Z5 | `idem_lookup` (10 000 opakování po `prune`, odpověď z outboxu) | p50 3,0 µs, p99 6,5 µs |
| Z6 | start uzlu nad segmentem 62 MiB (3900 záznamů po 16 KiB) | 156 ms (rozpočet obnovy uzlu < 5 s **splněno**) |

Z1 16 tenantů p99 16,5 ms proti spiku 10,6–13,4 ms: pod hranicí 2× z 12.2, ale ne na stejném stroji ani FS jako spike (btrfs s CoW, ne `nodatacow`), takže regresi to nedokazuje ani nevylučuje. Kritérium 1.0 (p99 < 10 ms s PLP) tento disk bez PLP ověřit nemůže.

Z5: rotace přidala k p99 0,5 ms (10,38 proti 9,88 ms), rozpočet 2 ms **splněno** (v šumu stroje).

### Z6

- **Replay při otevření tenanta**: 10 000 nepromítnutých mutací (plný překryv, `OVERLAY_CAP`) se přehraje a promítne za **50 ms** (rozpočet 2 s **splněno**). První čtení po restartu promítá, test proto měří replay i promítnutí.
- **Nejhorší sken utrženého konce: rozpočet 5 s splněno** (opraveno po K10). Konec `TAIL_MAX` − 64 B (≈ 4 MiB) plný platných kandidátů záznamů. Před opravou sken v bodě 3 kapitoly 3.2 počítal CRC kandidáta na každém bajtovém posunu, tedy O(délka konce × délka kandidáta): kandidáti 64 KiB → otevření **61,6 s**, kandidáti 512 KiB nad koncem 1 MiB → **32,7 s**, nejhorší případ (kandidát přes polovinu konce, ≈ 1 TiB CRC) extrapolovaný na řádově 15 minut. Teď sken spočítá CRC každého prefixu konce jednou (`CrcIndex` ve `format.rs`) a CRC kandidáta na libovolném posunu složí ze dvou prefixů (CRC je lineární), takže práce roste s délkou konce, ne s délkou kandidáta. Rozhodnutí skenu i formát se nemění. Release: kandidáti 64 KiB nad 4 MiB → **0,125 s** (12 MiB CRC), 512 KiB nad 1 MiB → **0,014 s** (2 MiB CRC), nejhorší případ, kandidáti 2 MiB nad 4 MiB → **0,052 s** (8 MiB CRC; dřív extrapolace ≈ 15 min). Test `z6_worst_tail_scan` běží v každém `cargo test` a hlídá počet bajtů prošlých CRC (nejvýš 5 × délka konce + jeden kandidát + 64 KiB), ne čas.

## 4. Rozbor nesplněných a podezřelých čísel

### 4.1 Z7: p99 nad 20 ms

Z7 má měřit vlastní režii uzlu, ale `POST` → `synced` zahrnuje i:

- **Pacer** účtu Googlu: 600 požadavků za minutu, tedy 100 ms mezi požadavky (`Pacer` v `crates/musubi-engine/src/jobs.rs`, limit z popisu poskytovatele). Doručení se řadí za ostatní požadavky účtu, hlavně za pravidelné dotazování Tasks a People (bez push) a za stažení ozvěny. Ocas se objeví zhruba po 40 vzorcích (20 s), kdy dotazování začne. Lokální build bez limitu na tmpfs: p99 z 101,7 ms na 33,4 ms, u Z8 medián ze 409 ms na 10 ms.
- `fdatasync` přijetí, `Sent` a `Outcome` v logu (na btrfs p50 22 ms proti 4,7 ms na tmpfs). Bez limitu na btrfs jeden vzorek trval 1,06 s (zaseknutý `fdatasync` sdíleného disku, **neověřeno**).

Zbytek nad 20 ms bez Paceru na tmpfs (33 ms) přisuzuji zatížení stroje (**neověřeno**; na klidném stroji změří nightly). Otevřená otázka pro vlastníka zůstává: má mít doručení u Paceru přednost před dotazováním na pozadí?

**Z7 a Z8 teď běží bez Paceru.** Rozestup požadavků je čas poskytovatele, ne režie uzlu (plán 12.2: Z7 je režie jádra proti falešnému poskytovateli bez odezvy). Konfigurace syncd má proto klíč `google.requests_per_minute` (výchozí 600 podle dokumentace Googlu; 0 rozestup vypne, jen pro benchmarky proti falešnému serveru). Vede do `GoogleConfig::requests_per_minute` a odtud do `Limits` v popisu poskytovatele, ze kterých si engine staví `Pacer`. Bench ho pro Z7 a Z8 nastaví na 0 (`unpaced_node` v `writes.rs`). Z2 dál běží s Pacerem, protože měří celou cestu k poskytovateli.

Spadlý `bench-smoke` (běh 46431747226, pokus 1: Z7 p99 685,1 ms při p50 5,5 ms, strážce 200 ms): příčinu jsem lokálně nezreprodukoval. Tentýž pokus měl i jiné ocasy výrazně nad pokusem 2 na stejném commitu (Z1 p99 39,2 proti 1,8 ms, Z4 p99 10,5 proti 1,2 ms), runner byl tedy zatížený. 685 ms odpovídá zhruba šesti 100ms slotům Paceru, tedy zápisu ve frontě za čteními na pozadí na pomalém runneru (**neověřeno**). Bez Paceru tahle cesta z měření mizí. Chybu probuzení doručení jsem hledal (`delivery_pass` přeskočí placement s běžící úlohou, `crates/musubi-engine/src/deliver.rs`). Zátěž čtyř souběžných zapisovatelů bez klidu mezi vzorky (3 × 400 zápisů) ale nedala žádné zaseknutí nad 73 ms, žádné čekání na 15s záchranný průchod. Produkční chybu tedy nehlásím a strážce zůstává ×10.

Po změně, `bench --smoke --only Z7`, 6 běhů na stroji se zátěží ~70 (20 jader): p99 12,6 / 20,2 / 71,1 / 97,5 / 81,2 / 75,8 ms, p50 2,5–55 ms, všechny pod strážcem 200 ms. Celé `bench --smoke` 5× při zátěži ~25: Z7 p99 17,3 / 39,1 / 29,8 / 25,9 / 32,1 ms, p50 7,7–14,4 ms, vše `ok`. Plný běh tamtéž: Z7 p50 64,2 ms, p99 121,7 ms (zátěž stroje, ne číslo k porovnání), Z8 p50 72,5 ms, p99 111,2 ms (dřív medián 409 ms, ten určoval Pacer).

### 4.2 Z8: medián 400 ms

Tři požadavky na událost (`PATCH` s `412`, `GET`, `PATCH`), jak plán čeká. S Pacerem určoval čas on (100 ms na požadavek, plus požadavky ozvěny a push před nimi), ne sloučení: bez limitu medián 10 ms, p99 56 ms. Proto teď Z8 běží bez Paceru (viz 4.1). Push změny u falešného Googlu závodí s aktualizací. Když delta dorazí první, uzel sloučí bez `412` (ve dvou bězích 1 a 3 z 50 vzorků). Takový vzorek se teď počítá zvlášť a do latence nejde. Běh selže, pokud bez `412` skončí víc než polovina vzorků (pak konflikt nic nezměřil).

### 4.3 `main.db` se `synchronous=FULL` (11. 12. 2026)

`main.db` teď commituje se `synchronous=FULL`, aby výpadek napájení nevzal zpět nic, co klient viděl (id entit, `seq` žurnálu, entitu, na kterou míří potvrzený zápis; `crates/musubi-syncd/tests/powerloss.rs`, režim `seen`). Cena je jeden `fdatasync` WAL na commit `main.db`. Měřeno na stejném stroji (btrfs, `TMPDIR=target/bench-tmp`), `bench --only Z1,Z3,Z4` a `acceptlog`, každé 3× před změnou (59b6052) a po ní, střídavě v jednom sledu. Load average (1 min) při bězích: před 3,9–10,3; po 1,1–2,7 (běh 1), 2,7–26,3 (běh 2), 4,5–26,3 (běh 3, začal na 26). Hodnoty jsou p50 / p99 / p99,9 v ms, běhy 1, 2, 3:

| # | Co | před (NORMAL) | po (FULL) |
| --- | --- | --- | --- |
| Z1 | 1 tenant | 1,5/4,1/11,9 · 1,5/4,4/11,4 · 1,5/4,0/11,7 | 2,4/10,4/13,3 · 2,4/42,3/69,8 · 5,3/21,0/31,3 |
| Z1 | 16 tenantů | 3,9/6,3/7,5 · 3,6/13,1/15,0 · 3,5/13,4/14,0 | 3,8/12,7/13,3 · 4,0/13,6/14,3 · 12,2/47,5/66,8 |
| Z1 | během importu | 2,5/11,6/28,1 · 2,1/16,7/43,1 · 2,1/11,8/15,5 | 3,4/12,5/19,9 · 3,5/14,5/20,0 · 7,4/33,3/79,9 |
| Z3 | v klidu | 0,5/2,5/6,9 · 0,4/1,8/8,6 · 0,4/2,5/15,5 | 1,9/10,8/11,8 · 1,8/10,6/15,2 · 1,9/11,3/13,5 |
| Z3 | během importu | 0,7/9,5/16,1 · 0,4/5,5/14,1 · 0,4/2,9/43,0 | 2,0/11,2/11,7 · 1,9/9,8/15,0 · 2,0/8,5/15,7 |
| Z4 | řídký provoz | 1,8/7,5/11,1 · 1,8/7,7/11,4 · 1,5/3,1/11,2 | 1,5/10,4/63,4 · 1,7/8,3/11,6 · 1,7/8,7/12,7 |
| `acceptlog` Z1 | 1 tenant | 1,01/1,88/10,31 · 1,00/4,47/17,73 · 1,00/5,16/11,02 | 0,96/1,89/10,20 · 1,31/9,45/16,23 · 1,00/3,24/10,25 |
| `acceptlog` Z1 | 16 tenantů | 2,16/3,98/12,50 · 1,98/3,93/12,84 · 2,16/13,30/18,90 | 2,13/4,13/12,84 · 3,53/12,92/19,38 · 2,06/4,04/13,02 |
| `acceptlog` Z4 | řídký provoz | 1,42/3,77/11,08 · 1,34/10,25/10,66 · 1,53/7,60/8,20 | 1,37/10,37/13,73 · 1,47/9,82/10,69 · 1,32/3,19/11,03 |

- **Z3 (`202` → promítnuto)** nese celý `fdatasync` promítnutí: p50 z 0,4–0,7 na 1,8–2,0 ms, p99 z 1,8–9,5 na 8,5–11,3 ms. To je cena holého `fdatasync` tohoto disku (bez PLP).
- **Z1 1 tenant** (`202` čeká na zámek překryvu, který drží commit promítnutí, a sdílí disk): p50 z 1,5 na 2,4 ms v bězích 1 a 2, p99 z 4,0–4,4 na 10,4 ms v klidném běhu 1. Ocasy běhů 2 a 3 (42,3 a 47,5 ms) padly do zátěže stroje 10–26 a nejsou k porovnání. Z1 16 tenantů a během importu se v klidných bězích 1–2 posunuly o 0–1 ms p50.
- **`acceptlog`** `main.db` nepíše; rozdíly jsou šum stroje.

## 5. Co chybí

- **Z4, varianta se záznamem o potvrzení v zápisu další dávky a bez něj** (ladicí přepínač z 12.2): přepínač v `acceptlog` není, změřený je jen řídký provoz a počet příkazů na `fdatasync`. `shortcut:` v hlavičce `benches/acceptlog.rs`.
- Z1 „přírůstek p99 ≤ 0,5 ms“ ze Z4 tím pádem neověřen.
- Scénáře `rsvp_*` a `organizer_*` (K8) v benchmarcích nejsou: **čeká na K8**.
- Jeden běh, jeden stroj, zatížený; žádné opakování pro rozptyl.
