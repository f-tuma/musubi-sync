# Fáze 3: test výpadku napájení (K2)

## 1. Otázka

Plán, kapitola 9 a K2: přežije accept log s outboxem a promítnutím skutečnou ztrátu nesynchronizovaných dat, nejen `kill -9`? Které řádky tabulky z kapitoly 3.2 při výpadku nastávají? Zastaví se někdy start po běžném výpadku, nebo se odřízne potvrzená dávka?

## 2. Rozsah

- Nástroj: **LazyFS** (FUSE), commit `3edad01aa936b81fed9bd64e47e725fc5ef6c977` (main z 12. 11. 2026), tarball ověřený SHA-256 `9c5004c4f704f059120daa2934a38a45002bda67ebd9e2d16a066a3499f5959d`; závislosti libpcache stejně připnuté (toml11 v3.7.1, spdlog v1.10.0). Build: `scripts/powerloss/build-lazyfs.sh` do prázdného adresáře mimo repozitář, nic nestahuje bez kontroly hashe.
- Souborový systém pod LazyFS: lokálně ext4 (`/tmp`), v CI ext4 hostovaného runneru. LazyFS drží vlastní page cache nad ním, takže výsledek nezávisí na FS pod ním; chování konkrétních FS (ext4, XFS, btrfs s `nodatacow`) ověřil `dm-log-writes` (kapitola 6).
- Zátěž: celý zapisovací řetězec fáze 3 (`Acceptor` s aplikátorem, `outbox.db`, promítnutí krok 1 a 2 do `main.db`, `Sent` a `Outcome` přes log), 16 tenantů, 4 vlákna, segmenty 32 KiB (časté rotace, bariéry a mazání segmentů), nečinné vyprázdnění po 1 ms.
- Test: `crates/musubi-store-sqlite/tests/powerloss.rs` (plán K2 uvádí binárku v `musubi-testkit`, ten ale smí záviset jen na `musubi-model`, viz `dependency_direction.rs`; test proto stojí vedle `accept_crash.rs` a spouští sám sebe jako potomka) (feature `crash-points`), skript `scripts/powerloss/run.sh <lazyfs> <kola> [seed]`, job `powerloss` v `.github/workflows/ci.yml` (200 kol v nightly a `workflow_dispatch`, 30 kol na PR a push).

## 3. FUSE na hostovaném runneru

První krok K2 (commit `b267b0a`, běh 46307877533, job 141487297774): **FUSE na `ubuntu-24.04` funguje bez roota.**

- `/dev/fuse` je `crw-rw-rw- root root 10, 229`; uživatel `runner` (uid 1001) ve skupinách `adm`, `users`, `docker`, `systemd-journal`; jádro `7.0.0-1018-aws`.
- `apt-get install libfuse3-dev fuse3`, build LazyFS a mount s `-o modules=subdir` prošly bez `sudo` (jen `apt-get` ho potřebuje).
- Sonda: zápis 5000 B, `fdatasync`, dalších 3000 B (velikost 8000), `lazyfs::clear-cache`, odpověď `finished::clear-cache`, velikost 5000. Nesynchronizovaná data se zahodila, synchronizovaná zůstala. Job trval 1 min 16 s.

Nightly job proto zůstává zapnutý a kritérium K2 stojí na LazyFS, ne na ručním běhu `dm-log-writes` (rozhodnutí 7 z 29. 11. 2026).

## 4. Metoda

Každé kolo pustí potomka (stejná testovací binárka, `powerloss_child`) na mountu LazyFS. Potomek vypíše `try` před každým přijetím a `acked`, `sent`, `synced` po každém potvrzení. Kolo ho zastaví v bodě daném protokolem, nikdy časem:

| Režim | Zastavení | Potom |
| --- | --- | --- |
| `clear` | `MUSUBI_CRASH_AT=<bod>:<k>` (12 pojmenovaných bodů logu, aplikátoru a promítnutí), `kill -9` po hlášce bodu | `lazyfs::clear-cache` (výpadek napájení) |
| `acks` | `kill -9` po náhodném počtu (1–200) potvrzení | `clear-cache` |
| `kill` | jako `clear`, polovina v `acceptlog-after-write` (po `write`, před `fdatasync`) | jen `kill -9`: page cache přežije, start obnovuje nesynchronizovaný konec; varianta H1, viz níže |
| `torn` | LazyFS `torn-op` na k-tý zápis (1–24) do prvního segmentu potomka, rozdělený na 3 díly, trvalé jen některé (`[1]` … `[2,3]`); LazyFS při tom spadne | `fusermount3 -uz`, nový mount |
| `hung` | není volený: LazyFS přestal odpovídat (kapitola 5) | LazyFS zabitý (jeho cache je pryč, tedy výpadek), `fusermount3 -uz`, nový mount |
| `restore` | `powerloss_restore_child`: uzel se přesune stranou jako záloha (log zůstane v uzlu) a `datadir::restore`, obnova `musubi-syncd restore`, ho z ní naplní (`restore-in-progress`, `restore_log`, tenanti přes `.restore.new` a přejmenování, `control.db` poslední); `kill -9` v bodě `restore-flagged`, `restore-marked`, `restore-tenant:<k>` nebo `restore-control` (režim `restore-interrupted`), v polovině kol až po dokončení | `clear-cache` |

Ověření po každém kole (`verify`):

- start (`Acceptor::open`) **nesmí selhat**: žádné zastavení z tabulky 3.2 ani jiná chyba;
- každé potvrzené přijetí z kola zopakované se stejným klíčem vrátí `Duplicate` s původní pozicí;
- v outboxech je každé dosud potvrzené přijetí (ze všech kol) právě jednou, na své pozici; žádná pozice ani klíč dvakrát; každá mutace má své doručení;
- před promítnutím `meta.projected` ≤ `meta.applied` (`outbox.db` se `synchronous=NORMAL`; `main.db` byl při tomto běhu také `NORMAL`, od PR #81 commituje s `FULL`); po něm nic nepromítnutého nezbývá;
- doručení s potvrzeným `Sent` je `sent` nebo `synced`, nikdy `pending` (tedy nikdy nové odeslání, `sent` se po restartu řeší přes `locate` jako nejisté); s potvrzeným `Outcome` je `synced`;
- **H1** (každé kolo `kill`): po startu klient zopakuje přijetí, na která nedostal odpověď (`try` bez `acked`), a dostane potvrzení; potom `clear-cache` a nové ověření: každé takto potvrzené přijetí musí přežít;
- **obnova** (kolo `restore`): nedokončená obnova nechá `restore-in-progress` a start ji odmítne (`StartRefused::RestoreInterrupted`). Test pak jako provozovatel pustí obnovu znovu; ta rozepsanou obnovu smaže sama (log nechá) a doběhne, následuje další `clear-cache`. Po dokončené obnově je značka v `control.db` i ve všech outboxech rovna `R`;
- řádek tabulky 3.2: recovery hlásí stav konce logu sondou `Event::Tail(TailState)` (jen s `crash-points`, mimo zmrazené kontraktní moduly); test ho počítá po režimech.

Gate je fail-closed: `powerloss` je `#[ignore]` a bez proměnných prostředí selže; `run.sh` vyžaduje nulový exit i řádek `powerloss: ok rounds=<N> hung=<H>`. Test selže, když se zasekla víc než 10 % kol (`MAX_HUNG_PERCENT`) nebo když žádné kolo nedošlo ke svému bodu pádu: běh, který nic necvičil, neprojde.

## 5. Výsledek

Lokálně (2026-11-29, CachyOS, jádro 7.3.6, ext4), větev tohoto PR po rebase na `main` s K7: **200 kol, žádný nález.**

Seed `1795989310794666415`, 125,4 s. 200 kol: 69 `clear`, 35 `acks`, 40 `kill` (každé s ověřením H1 po `clear-cache`), 50 `torn`, 6 `restore`, 0 `hung`. Potvrzeno a ověřeno: 7991 přijetí, 5304 `Sent`, 2639 `Outcome`; H1 zopakoval 34 nepotvrzených přijetí a všechna po výpadku přežila. Body pádu: `acceptlog-after-write` 26, `project` 11, `acceptlog-before-write` 10, `project-committed` 9, `acceptlog-after-sync` 8, `outbox-apply` 8, `acceptlog-apply-committed` 7, `acceptlog-rotate-sealed` 7, `insert-deliveries` 7, `acceptlog-before-unlink` 6, `acceptlog-after-unlink` 5, `acceptlog-segment-created` 5. Obnova: značka v `control.db` je na konci 7625, tedy aspoň jedna obnova doběhla celá; poslední skončila po 11 označených outboxech (značky 8823 a 7625 vedle sebe) a start přesto prošel.

Předtím čtyři lokální běhy po 200 kolech před rebase (první bez `restore` a H1): tři bez nálezu, ve zbývajícím se v kole 196 zasekl LazyFS (viz níže).

**Opakování pro vstupní bránu E2 pilotu A** (2026-12-23, `ac27ab8`, strom `e7064ea` shodný s `28a9952` na `main`, jádro 7.3.9, `scripts/ci.sh --nightly --only powerloss`, 365 s): **200 kol úložiště i 200 kol celého uzlu bez nálezu.** Accept log se od předchozího běhu přepracoval (#125, #126, #131).

- Úložiště, seed `1797998110294522031`: 69 `clear`, 58 `torn`, 34 `kill`, 33 `acks`, 5 `restore`, 1 `restore` přerušená, 0 `hung`; 7987 přijetí, 5379 `Sent`, 2706 `Outcome`, H1 zopakoval 33 přijetí.
- Celý uzel (kapitola 5a), seed `1797998335994085864`: 57 `acks`, 55 `held`, 51 `lost`, 37 `seen`; 603 potvrzených vytvoření, 41 bez odpovědi, všech 51 ztracených odesláno znovu.

**Opakování pro nasazovaný commit pilotu A** (2026-12-23, `e7fdabd`; od `028b7dd` na `main` se liší jen testem `crates/musubi-testkit/tests/google_server/push.rs`; `scripts/ci.sh --nightly --only powerloss`, 318 s): **200 kol úložiště i 200 kol celého uzlu bez nálezu.** Úložiště: 6638 přijetí, 4177 odeslaných, 2100 `synced`, 0 `hung`. Celý uzel: 549 potvrzených vytvoření, 55 ztracených odesláno znovu, všech 7 bodů pádu.

**Opakování po sloučení výsledku a stavu doručení do jednoho čekaného flushe** (#165, 2026-12-23, jádro 7.3.9, `run.sh <lazyfs> 30`): **30 kol úložiště i 30 kol celého uzlu bez nálezu.** Změna zapisuje `Outcome` bez vlastního čekání (plán 4.1).

- Úložiště: 9 `torn`, 8 `clear`, 8 `kill`, 3 `acks`, 2 `restore`, 0 `hung`; 909 přijetí, 546 `Sent`, 259 `Outcome`, H1 zopakoval 10 přijetí.
- Celý uzel (kapitola 5a): 10 `held`, 8 `acks`, 5 `lost`, 5 `seen`, 2 `done`; 83 potvrzených vytvoření, 6 bez odpovědi, všech 5 ztracených odesláno znovu.

**Opakování pro zápis do rezervy z nul** (#167, 2026-12-23, jádro 7.3.9, `run.sh <lazyfs> 30`): **30 kol úložiště i 30 kol celého uzlu bez nálezu.** Log běžel s rezervou 1 MiB (plán 3.1).

- Úložiště: 12 `kill`, 8 `torn`, 5 `clear`, 5 `acks`, 0 `hung`; 1309 přijetí, 887 `Sent`, 445 `Outcome`, H1 zopakoval 8 přijetí. Žádné kolo `restore`. Nové body `acceptlog-room-written` a `acceptlog-segment-replace` nastaly po jednom.
- Celý uzel (kapitola 5a): 9 `held`, 6 `lost`, 6 `seen`, 5 `done`, 4 `acks`; 48 potvrzených vytvoření, 3 bez odpovědi, všech 6 ztracených odesláno znovu.

Tabulka níže je z původního běhu.

### Stavy podle řádků tabulky 3.2

| Řádek tabulky 3.2 | `TailState` | Počet |
| --- | --- | --- |
| poslední dávka neporušená, `C` chybí | `NoCommit` | 111 (`clear` 43, `acks` 34, `kill` 34) |
| poslední dávka s `C`, nic za ní (po `kill -9` i konec, který byl jen v page cache) | `Sealed` | 44 (`clear` 21, `acks` 1, `kill` 6, H1 16) |
| v posledním segmentu žádná celá dávka: prázdný segment po předchozím startu, nebo jen neúplná dávka (odřízne se celá) | `NoBatch` | 38 (`clear` 5, H1 24, `restore` 6, `torn` 3) |
| poslední dávka neporušená, za ní utržené `C` nebo utržený začátek dalšího zápisu (`C(N)` na začátku posledního zápisu) | `TornAfterBatch` | 24 (`torn`) |
| platné samostatné `C(N)` (nečinné vyprázdnění), za ním utržený `W(N+1)` | `CommitThenTornWrite` | 8 (`torn`) |
| platné `C(N)` na začátku `W(N+1)`, dávka N+1 jen zčásti | `CommitThenPartialBatch` | 15 (`torn`) |
| poslední segment s utrženou nebo nulovou hlavičkou | `TornHeader` | 0 |
| kterýkoli řádek se zastavením | (chyba startu) | **0** |

Celkem 240 startů (200 kol a 40 ověření H1). Řádek „po `kill -9` ponechaný konec“ nastal ve všech 40 kolech `kill`: start ho ponechal (`NoCommit` 34, `Sealed` 6), zapečetil a následný `clear-cache` z něj nic potvrzeného nevzal.

Řádky se zastavením (poškozený záznam pod platným `C`, poškozený bajt před platným záznamem, poškozený ne-poslední segment, díra, cizí `log_id`, `TailTooLong`, outbox nad hlavou logu, hlava pod `restored_at_pos`) **nenastaly ani jednou**. Utržená hlavička posledního segmentu (`TornHeader`) se v LazyFS nevyskytla (příčinu test nezkoumal); řádek kryje jednotkový test `acceptlog_tail_state_names_the_row`.

Výslovně podle K2:

- **Potvrzená dávka se nikdy neodřízla**: každé potvrzené přijetí všech kol bylo po každém startu v outboxu na své pozici a jeho opakování vrátilo tutéž pozici.
- **Start se po běžném výpadku nikdy nezastavil.**
- Poslední potvrzená dávka bez `C` zůstala (`NoCommit` po `clear`/`acks`, `TornAfterBatch` po `torn`); utržené `C(N)` na začátku posledního zápisu dávku N neodstranilo (`TornAfterBatch`, `CommitThenPartialBatch`). Náhradní návrh se dvěma `fdatasync` z kapitoly 3.2 proto není potřeba.

### Nález mimo fázi 3: odvozená doručení (R10)

Varianta testu, v níž promítnutí krok 1 přidalo doručení k umístění, které `Accept` neměl (jako budoucí pravidla fáze 5), a `Sent`/`Outcome` šly na něj, **se hned v prvním kole `clear` v bodě `project-committed` zastavila při startu:** `store corrupt: position 8: no delivery of mutation 4 to …` (reprodukováno dvakrát). Odvozené doručení zapsané se `synchronous=NORMAL` se ztratilo, `Sent` v logu ho přežil a aplikátor odmítne `Sent` k neznámému doručení jako poškození. Riziko R10 je tedy horší, než plán uvádí: nejde jen o ztracené doručení, ale o zastavený start. Ve fázi 3 odvozená doručení nevznikají (každá mutace má jedno umístění, známé při přijetí), a proto to teď vynucuje kód: `Outbox::insert_deliveries` odmítne doručení, které apply nevytvořilo, jako `Corrupt`, takže chyba se ukáže při promítnutí, ne až po výpadku. Varianta testu (`MUSUBI_PL_DERIVED`) tím ztratila smysl a je odstraněná. Fáze 5 musí odvozená doručení poslat přes log nebo bariérou dřív, než pro ně kdokoli zapíše `Sent`, teprve pak tu kontrolu uvolní a variantu vrátí.

### LazyFS se zasekne

Jednou za zhruba 600 kol se LazyFS zasekl: všechna jeho vlákna ve `futex_wait`, vlákna potomka ve `fuse_chan_send`, v logu LazyFS dávka hlášek `Calling a sparse write` (zápis za konec souboru; že jde o alokaci `-shm` SQLite, je **(neověřeno)**) a pak nic. Příčinu uvnitř LazyFS test nezkoumal (`ptrace` na cizí proces bez roota nejde). Je to chyba nástroje, ne uzlu: když potomek 30 s nic nevypíše, test zkusí `stat` na mountu; když ani ten do 10 s nevrátí, LazyFS zabije a kolo ověří jako výpadek (režim `hung`). Když `stat` projde, potomek se zasekl sám a test selže. Ověřeno ručně: `SIGSTOP` na LazyFS dá kolo `hung` a test projde; `SIGSTOP` na potomka dá „the child stalled“ a test selže. Je to jediný časový limit v testu a slouží jen k rozpoznání zaseknutí, ne k určení bodu pádu.

## 5a. Celý uzel nad falešným Googlem (K10)

K10, položky 4 a 5 Hotovo: test výše končí u outboxu a promítnutí, nevidí `locate` ani počet zápisů u poskytovatele. Proto druhý test, `crates/musubi-syncd/tests/powerloss.rs` (feature `crash-points`, `#[ignore]`, stejné proměnné `MUSUBI_LAZYFS`, `MUSUBI_PL_WORK`, `MUSUBI_PL_ROUNDS`, `MUSUBI_PL_SEED`): binárka `musubi-syncd` s datovým adresářem na mountu LazyFS (`control.db`, `main.db`, `outbox.db` i accept log), falešný Google v procesu testu, zápisy přes `POST /v1/mutations`. `run.sh` ho pouští po testu úložiště a vyžaduje řádek `powerloss-syncd: ok rounds=<N> …`; job `powerloss` tedy běží oba se stejným počtem kol.

| Režim | Zastavení | Ověření po startu |
| --- | --- | --- |
| `held` | falešný Google provede vložení a odpověď zadrží (`hold_answers`); `kill -9` + `clear-cache` | žádné nové vložení události (počítadlo `POST …/events` falešného serveru), událost u Googlu právě jednou, stav `synced`: `Sent` bez `Outcome` se nikdy neposílá znovu, řeší se přes `locate` |
| `lost` | Google požadavek zadrží, po výpadku ho zahodí bez provedení (`drop_held`, 503) | `locate` nic nenajde, právě jedno nové vložení, událost u Googlu právě jednou, stav `synced` |
| `done` | klient dostal `synced` a `Outcome` ještě čeká na další synchronizaci logu; `kill -9` + `clear-cache` ho ztratí | stav `synced` podle značky v `main.db` (plán 4.1); Google nedostane ani nové vložení, ani dotaz na událost |
| `acks` | vytváření do bodu pádu (`MUSUBI_CRASH_AT`, 7 bodů logu, aplikátoru a promítnutí) nebo do n potvrzení; pak výpadek | každé dosud potvrzené vytvoření (ze všech kol) skončí `synced` s právě jednou událostí u Googlu |

Po každém startu `meta.projected` (`main.db`) ≤ `meta.applied` (`outbox.db`, `Outbox::read_meta`). Stav jiný než `synced` u potvrzené mutace test shodí: Google tu nic neodmítá a id události je rezervovaný klíč, takže `locate` vždy rozhodne (`uncertain` je chyba).

### Výsledek

Lokálně (2026-11-30, CachyOS, jádro 7.3.6, `/tmp` na tmpfs pod LazyFS), po opravách níže, **bez nálezu**:

- `run.sh <lazyfs> 30` (oba testy, náhodný seed): úložiště 30 kol (7 `clear`, 6 `acks`, 11 `kill`, 4 `torn`, 2 `restore`, 0 `hung`; 1501 přijetí), uzel 30 kol (9 `held`, 9 `lost`, 12 `acks`; 94 potvrzených vytvoření, z toho 7 až po opakování bez odpovědi, všechna `synced`; body `acceptlog-after-sync` 2, `acceptlog-after-write` 2, `project` 2, `insert-deliveries` 1, `project-committed` 1).
- seed `1796039493138505009` (ten, na kterém dřívější verze testu selhala, viz níže), 40 kol: 9 `held`, 16 `lost`, 15 `acks`; 122 potvrzených, všechna `synced`; body `insert-deliveries` 3, `acceptlog-after-write`, `outbox-apply`, `project`, `project-committed` po 2, `acceptlog-after-sync`, `acceptlog-apply-committed` po 1; 84 s.
- Před úpravou opakování (níže) seed 7, 40 kol, a seed 11, 30 kol: bez nálezu.

`uncertain` nevzniklo ani jednou: `locate` vždy rozhodl. Ve všech kolech `lost` šlo vytvoření po startu znovu právě jednou, v kolech `held` ani jednou.

Chyba testu, ne uzlu: první verze počítala vložení u Googlu za celé kolo, takže vytvoření bez odpovědi z předchozího kola `acks`, doručené až po restartu, se připočetlo kolu `lost` („sent 2 times“). Kolo `acks` teď po restartu zopakuje vytvoření bez odpovědi se stejným klíčem (jako klient) a počká, až se vyřeší.

Dříve test našel tři chyby v produkčním kódu; 1 a 2 opravuje tento PR, 3 už opravil #77:

1. **Výpadek vzal zpět objevenou kolekci.** `apply_discovery` zapisoval kolekce se `synchronous=NORMAL`; po výpadku je nové objevení založilo s novým náhodným id a potvrzené vytvoření v kolekci, jejíž id klient dostal, skončilo `404 not_found`. Id kolekce si uzel vymýšlí a klient je používá v potvrzených mutacích, takže zápis objevení je teď trvalý (`crates/musubi-store-sqlite/src/tenant.rs`, `apply_discovery`; od PR #81 commituje celý `main.db` se `synchronous=FULL`).
2. **Ozvěna vytvoření v Google Kalendáři vznikla jako druhá entita.** Google provider odvozoval id události hashem z kolekce a klientského klíče, ale prozatímní položka nese klientský klíč (kontrakt `WriteOp::Create::client_key`: „the remote id where the provider takes one (Google Calendar …)“, plán 4.1). Stažení delty mezi provedením vložení a odpovědí (s výpadkem okno trvá až do restartu) tedy založilo cizí položku s klíčem Googlu a `delivered` pak navždy padalo na `UNIQUE constraint failed: items.collection, items.key`. `event_id` teď je klientský klíč, tedy rezervovaný klíč vytvořeného umístění (`reserved_key`, 26 znaků base32hex); jiný klíč je trvalé odmítnutí, žádný hash (`crates/musubi-google/src/write.rs`, `event_id` a `created_key` z #77 z něj odvozují totéž). Přechod z dřívějších hashových id podporovaný není: nic ještě nevyšlo.
3. **`locate` po restartu nepoznal vlastní událost.** Porovnání s odeslaným cílem ignorovalo jen `updated`, ne `created`, které Google k události doplní; výsledek byl `remote_id_collision` a doručení `failed`. Opraveno v #77: `project_event` v `crates/musubi-google/src/encode.rs` vynechá pole, která nastavuje server.

Chyby 2 a 3 pokrývá i rychlý test bez LazyFS `a_create_done_before_a_kill_is_located_after_the_restart` (`crates/musubi-syncd/tests/write.rs`, `kill -9` místo výpadku); bez kterékoli z oprav selže.

Omezení: jen Google (DAV a iCloud test nepokrývá), jen vytváření událostí v jednom kalendáři, jeden tenant. Kolo `held` dojde ke vyřešení až průchodem obnovy doručení (15 s po startu) nebo otevřením zapisovače tenanta.

## 6. `dm-log-writes`

`scripts/powerloss/dm-log-writes.sh <ext4|xfs|btrfs> <testovací binárka> <replay-log>` spouští koordinátor ručně podle kapitoly 9: při přijetí změn `acceptlog` a před K11. Potřebuje root, loop zařízení a device-mapper, takže běží jen ve VM.

Skript založí uzel na zařízení `log-writes`, `sync` a značku `setup`. Potomek pak přijímá až do `acceptlog-after-sync:$KILL_AT` a dostane `kill -9`. Druhý potomek nastartuje nad konec logu, který po `kill -9` zůstal v page cache, přijímá do `acceptlog-after-sync:$END_AT` a dostane `kill -9`. Pak skript přehraje log od značky `setup` ke každému FUA zápisu a ke každé značce `a<pozice>`, připojí kopii a pustí `powerloss_step`. Start nesmí selhat, žádný klíč ani pozice nesmí být dvakrát, mutace nalezená v jednom bodě musí být ve všech pozdějších a v posledním stavu (konec logu) musí být každé potvrzené přijetí. Značku `a<pozice>` zapíše potomek po každé odpovědi klientovi; v tom bodě musí být každé přijetí potvrzené do té pozice. Je potřeba kvůli rezervě z nul (plán 3.1): zápis do ní nemění délku souboru, jeho `fdatasync` proto končí flushem bez FUA a sám by bod nevytvořil. Skript vypíše počet bodů a stavy konce logu (`TailState`).

### Výsledek

Běh z 12. 12. 2026, `main` na `9e53ca6` s opravami skriptu níže, výchozí `KILL_AT=60` a `END_AT=200`: **na všech třech FS bez nálezu.** Start se v žádném bodě nezastavil, žádná mutace nalezená v dřívějším bodě nezmizela a v posledním stavu bylo každé potvrzené přijetí.

| FS | mount | FUA bodů | potvrzených přijetí | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | `TornHeader` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 904 | 156 | 753 | 106 | 39 | 4 | 2 | 107 s |
| XFS | výchozí | 860 | 153 | 707 | 106 | 45 | 0 | 2 | 133 s |
| btrfs | `nodatacow` | 468 | 174 | 362 | 79 | 27 | 0 | 0 | 57 s |

Stav konce v posledním stavu byl na všech FS `NoCommit`. `TornAfterBatch`, `CommitThenTornWrite` ani řádek se zastavením nenastaly. Předchozí běh ext4 se stejnou kontrolou (jen se špatným souhrnem, viz níže) dal 890 bodů bez nálezu: `NoCommit` 734, `NoBatch` 108, `Sealed` 41, `CommitThenPartialBatch` 4, `TornAfterBatch` 3. Počty bodů a stavů se mezi běhy liší, protože se liší časování vláken potomka.

Výslovně podle K2: **potvrzená dávka se neodřízla** (každý bod viděl všechno, co viděl bod před ním, a konec obsahoval každé potvrzené přijetí) a **start se po výpadku nezastavil** v žádném z 2232 bodů. `TornHeader` (hlavička nového segmentu ještě nebyla trvalá), který LazyFS nikdy nevyvolal, tu nastal na ext4 i XFS a start ho prošel.

**Opakování pro vstupní bránu E2 pilotu A** (2026-12-23, `ac27ab8`, strom shodný s `28a9952` na `main`, jádro 7.3.9, výchozí `KILL_AT=60` a `END_AT=200`): **na všech třech FS bez nálezu** v žádném z 2422 bodů. Stav konce v posledním stavu byl na všech FS `NoCommit`.

| FS | mount | FUA bodů | potvrzených přijetí | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | `TornHeader` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 964 | 155 | 765 | 128 | 67 | 2 | 2 | 122 s |
| XFS | výchozí | 934 | 141 | 747 | 130 | 57 | 0 | 0 | 150 s |
| btrfs | `nodatacow` | 524 | 172 | 379 | 87 | 58 | 0 | 0 | 72 s |

**Opakování pro #165** (2026-12-23, jádro 7.3.9, výchozí `KILL_AT=60` a `END_AT=200`): **na všech třech FS bez nálezu** v žádném z 2314 bodů. Stav konce v posledním stavu byl na všech FS `NoCommit`.

| FS | mount | FUA bodů | potvrzených přijetí | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | `TornHeader` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 918 | 148 | 777 | 42 | 95 | 4 | 0 | 130 s |
| XFS | výchozí | 912 | 152 | 783 | 40 | 83 | 4 | 2 | 192 s |
| btrfs | `nodatacow` | 484 | 177 | 386 | 25 | 73 | 0 | 0 | 124 s |

**Opakování pro #167** (2026-12-23, jádro 7.3.9, výchozí `KILL_AT=60` a `END_AT=200`): **na všech třech FS bez nálezu** v žádném z 2501 bodů. Body jsou FUA zápisy a značky `a<pozice>`. Stav konce v posledním stavu byl na všech FS `NoCommit`.

| FS | mount | FUA bodů | značek potvrzení | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | `TornAfterBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 776 | 158 | 650 | 38 | 243 | 2 | 1 | 121 s |
| XFS | výchozí | 776 | 134 | 744 | 37 | 126 | 3 | 0 | 190 s |
| btrfs | `nodatacow` | 500 | 157 | 409 | 20 | 228 | 0 | 0 | 100 s |

### Varianta H1

`H1=1 scripts/powerloss/dm-log-writes.sh …` pustí místo dvou potomků variantu „kill, restart, opakování, výpadek" z kapitoly 9 plánu, stejně jako kolo `kill` v `acceptlog-after-write` u LazyFS (kapitola 5). První potomek jen přijímá (`MUSUBI_PL_ACCEPTS_ONLY`, žádné `Sent` ani `Outcome`, viz Opravy skriptu 4) do `acceptlog-after-write:$KILL_AT` (po `write`, před `fdatasync`) a dostane `kill -9`. Druhý potomek, `h1::powerloss_repeat_child`, nastartuje nad konec logu v page cache, z výstupu prvního vezme každý klíč, který má `try` a nemá `acked`, a zopakuje ho se stejným klíčem jako klient. Každou odpověď vypíše jako `acked` a řádkem `repeat … new|duplicate` řekne, zda start klíč našel v konci logu. Pak dostane `kill -9` a skript zapíše značku `h1`. Výpadek je poslední FUA bod před `h1`: stav bez všeho, co po posledním flushi nebylo trvalé. V tom bodě `powerloss_step` kromě obvyklých kontrol vyžaduje každé dosud potvrzené přijetí, opakovaná včetně. Skript selže, když žádné opakování nebylo `duplicate` (pak H1 neproběhla) nebo před `h1` není žádný FUA bod. Přehrání ostatních bodů a kontrola posledního stavu zůstaly beze změny.

Běh z 12. 12. 2026, větev `dm-log-writes-h1` (základ `e3ddd67`), `H1=1`, výchozí `KILL_AT=60`: **na všech třech FS bez nálezu.** Opakované přijetí, potvrzené po restartu, bylo v bodě výpadku na každém FS. Start se nezastavil v žádném bodě a žádný klíč nebyl dvakrát.

| FS | mount | FUA bodů | potvrzených přijetí | z toho opakovaných (`duplicate`) | bod výpadku (záznam, stav konce) | `NoCommit` | `NoBatch` | `Sealed` | `TornAfterBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 314 | 50 | 1 (1) | 3677, `NoBatch` | 161 | 117 | 23 | 13 | 293 s |
| XFS | výchozí | 292 | 46 | 1 (1) | 1422, `NoBatch` | 170 | 113 | 9 | 0 | 108 s |
| btrfs | `nodatacow` | 171 | 47 | 1 (1) | 4266, `NoBatch` | 90 | 74 | 7 | 0 | 33 s |

Stav konce v posledním stavu byl na všech FS `NoBatch`. Doba ext4 je delší kvůli zátěži hostitele (load average kolem 70 od jiných procesů), ne kvůli testu. Předchozí běh téže varianty (bez řádku `repeat` a jeho kontroly) prošel také: ext4 296 bodů, 48 potvrzených, 1 opakované; XFS 320, 41, 3; btrfs 178, 46, 1.

Při `kill -9` v `acceptlog-after-write` zůstane bez odpovědi jen dávka, kterou zapisovač právě zapsal. Opakování je proto v běhu jen jedno až tři.

**Opakování s opraveným skriptem** (2026-12-23, commit `4d7dbd0`, kód uzlu shodný s `28a9952` na `main`, jádro 7.3.9, `KILL_AT=60`): **na všech třech FS bez nálezu** v žádném z 1101 bodů. Výchozí varianta na ext4 s týmž skriptem prošla také (964 bodů, 151 potvrzených).

| FS | mount | FUA bodů | potvrzených přijetí | z toho opakovaných (`duplicate`) | bod výpadku (záznam, stav konce) | `NoCommit` | `NoBatch` | `Sealed` | `TornAfterBatch` | `CommitThenPartialBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 432 | 70 | 1 (1) | 4321, `NoBatch` | 236 | 139 | 47 | 9 | 1 | 55 s |
| XFS | výchozí | 432 | 62 | 2 (1) | 1685, `NoCommit` | 265 | 132 | 35 | 0 | 0 | 66 s |
| btrfs | `nodatacow` | 237 | 68 | 1 (1) | 4945, `NoBatch` | 119 | 88 | 30 | 0 | 0 | 31 s |

**Opakování pro nasazovaný commit pilotu A** (2026-12-23, `e7fdabd`; od `028b7dd` na `main` se liší jen testem `crates/musubi-testkit/tests/google_server/push.rs`): **na všech třech FS bez nálezu**, výchozí varianta i H1. Outbox se od předchozího běhu zavírá bez checkpointu (#147).

| FS | FUA bodů | potvrzených přijetí | FUA bodů s H1 | potvrzených přijetí s H1 |
| --- | --- | --- | --- | --- |
| ext4 | 904 | 137 | 348 | 63 |
| XFS | 834 | 143 | 324 | 65 |
| btrfs `nodatacow` | 457 | 162 | 165 | 65 |

**Opakování pro #165** (2026-12-23, jádro 7.3.9, `H1=1`, výchozí `KILL_AT=60`): **na všech třech FS bez nálezu.**

| FS | mount | FUA bodů | potvrzených přijetí | z toho opakovaných (`duplicate`) | bod výpadku (záznam, stav konce) | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 320 | 64 | 1 (1) | 3701, `NoBatch` | 232 | 47 | 39 | 2 | 73 s |
| XFS | výchozí | 308 | 71 | 2 (1) | 1573, `NoCommit` | 235 | 38 | 35 | 0 | 64 s |
| btrfs | `nodatacow` | 164 | 62 | 1 (1) | 4260, `NoBatch` | 122 | 22 | 20 | 0 | 26 s |

**Opakování pro #167** (2026-12-23, jádro 7.3.9, `H1=1`, výchozí `KILL_AT=60`): **na všech třech FS bez nálezu** v žádném z 1011 bodů.

| FS | mount | FUA bodů | značek potvrzení | z toho opakovaných (`duplicate`) | bod výpadku (záznam, stav konce) | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 312 | 61 | 4 (4) | 3809, `NoBatch` | 201 | 47 | 124 | 1 | 47 s |
| XFS | výchozí | 322 | 68 | 4 (2) | 1707, `NoCommit` | 149 | 37 | 203 | 1 | 65 s |
| btrfs | `nodatacow` | 183 | 65 | 4 (4) | 4481, `NoBatch` | 170 | 21 | 57 | 0 | 29 s |

### Varianta WAL=1

`WAL=1 scripts/powerloss/dm-log-writes.sh …` kontroluje commity `main.db`. Od překladu s `HAVE_FDATASYNC` (plán fáze 1, kapitola 6.5) commit, který přepisuje už dost dlouhý WAL, nemění metadata souboru a může skončit flushem bez FUA zápisu, takže přehrávání k FUA bodům by ho minulo. Potomek (`wal::powerloss_wal_child`) proto po každém commitu, který se vrátil, zapíše značku do logu zařízení. Do logu se zápis dostane, až když ho pokryl flush, takže u značky leží jen to, co by přežilo výpadek hned po commitu. U každé značky se připojí kopie, tenant se otevře a musí mít každý commit do ní.

**Běh s `HAVE_FDATASYNC` a WAL psaným dopředu** (2026-12-23, větev `sqlite-fdatasync`, jádro 7.3.9): **na všech třech FS bez nálezu**, na každém 80 commitů. Tentýž kód prošel i ostatními variantami:

| FS | varianta | FUA bodů | potvrzených přijetí | `NoCommit` | `NoBatch` | `Sealed` | `CommitThenPartialBatch` | doba |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| ext4 | výchozí | 766 | 145 | 643 | 42 | 79 | 2 | 106 s |
| XFS | výchozí | 754 | 135 | 629 | 42 | 83 | 0 | 173 s |
| btrfs | výchozí | 465 | 170 | 373 | 23 | 69 | 0 | 85 s |
| ext4 | `H1=1` | 298 | 63 | 210 | 47 | 39 | 2 | 47 s |
| XFS | `H1=1` | 278 | 65 | 204 | 47 | 27 | 0 | 64 s |
| btrfs | `H1=1` | 157 | 72 | 107 | 22 | 28 | 0 | 22 s |

V každém běhu H1 bylo jedno opakování a našlo svůj klíč v konci logu (`duplicate`). LazyFS, `run.sh <lazyfs> 30`, prošel také: úložiště 30 kol (11 `torn`, 10 `clear`, 5 `acks`, 3 `kill`, 1 `restore` přerušená, 0 `hung`; 1283 přijetí, 910 `Sent`, 463 `Outcome`), uzel 30 kol (9 `held`, 9 `acks`, 7 `seen`, 5 `lost`; 73 potvrzených).

**Opakování s ořezem nul při zavření tenanta** (2026-12-23, commit `add3229`, totéž jádro): zase bez nálezu. LazyFS po 30 kolech úložiště i uzlu, `WAL=1` na všech třech FS po 80 commitech, výchozí varianta 770 bodů na ext4, 770 na XFS a 442 na btrfs, `H1=1` 320, 294 a 166.

### VM a prostředí

- Hostitel: CachyOS, jádro `7.3.8-1-cachyos`, QEMU 11.1.4 s KVM.
- VM: virtme-ng 1.42 (`uv tool install virtme-ng`), `vng -r` (jádro hostitele, kořen hostitele jako overlay, root ve VM), 8 vCPU, 16 GiB RAM; `/tmp` ve VM je overlay s tmpfs (7,9 GiB), na něm obrazy skriptu. Jádro VM: `Linux virtme-ng 7.3.8-1-cachyos #1 SMP PREEMPT_DYNAMIC Mon, 07 Dec 2026 10:17:12 +0000 x86_64`, moduly `loop` a `dm-log-writes`.
- Nástroje z hostitele: mke2fs 1.47.4, mkfs.xfs 7.2.1, btrfs-progs 7.3, dmsetup (knihovna 1.02.218).
- `replay-log` z xfstests (`https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git`, commit `7164121`).
- `vng` potřebuje pro initramfs statický busybox; busybox z `/usr/lib/initcpio` je dynamický a VM s ním spadla (`Failed to execute /init`). Použitý busybox 1.37.0 (SHA-256 tarballu `3311dff32e746499f4df0d5df04d7eb396382d7e108bb9250e7b519b837043a4`) sestavený s `CONFIG_STATIC=y`.

### Příkazy

```sh
# hostitel, bez roota
uv tool install virtme-ng
git clone --depth 1 https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git /tmp/xfstests
gcc -O2 -Wall -o /tmp/dmlog-tools/replay-log /tmp/xfstests/src/log-writes/replay-log.c /tmp/xfstests/src/log-writes/log-writes.c
# busybox 1.37.0: make defconfig, CONFIG_STATIC=y, bez CONFIG_TC a SHA*_HWACCEL, make
cp busybox-1.37.0/busybox /tmp/dmlog-tools/busybox
cargo test --release -p musubi-store-sqlite --features crash-points --test powerloss --no-run
# pro každý FS (ext4, xfs, btrfs), výstup do sdíleného adresáře
vng -r --busybox /tmp/dmlog-tools/busybox --user root -m 16G -p 8 --rwdir=/tmp/dmlog-out \
  --exec "/tmp/dmlog-runner/guest.sh ext4"
# guest.sh (ve VM, root): modprobe loop; modprobe dm-log-writes; pak
scripts/powerloss/dm-log-writes.sh ext4 target/release/deps/powerloss-<hash> /tmp/dmlog-tools/replay-log
# varianta H1
H1=1 scripts/powerloss/dm-log-writes.sh ext4 target/release/deps/powerloss-<hash> /tmp/dmlog-tools/replay-log
```

### Opravy skriptu

Skript před během z 12. 12. 2026 nikdy neběžel a měl tři chyby; čtvrtou ukázalo opakování H1 23. 12. 2026. Žádná nebyla v kódu uzlu:

1. **Přehrávání začínalo u `mkfs`, ne po založení uzlu.** První FUA body ležely uprostřed `setup` (adresář `node` ještě neexistoval, `control.db` prázdný), start pak selhal (`accept log store: store backend error`, později `unable to open database file: …/outbox.db`). Založení uzlu v testu není odolné vůči pádu a test LazyFS ho dělá před každou chybou. Skript teď po `setup` a `sync` zapíše značku `setup` a přehrává od ní.
2. **`grep '^powerloss-step:'` nikdy nic nenašel**: s `--nocapture` libtest tiskne `test powerloss_step ... ` na začátek téhož řádku. S `pipefail` by skript skončil chybou u prvního bodu. Teď `grep -o 'powerloss-step:.*'`.
3. **Souhrn stavů** řadil celé řádky (`entry N: …`) a teprve pak ořezával, takže `uniq -c` nesčítal. Teď ořízne, seřadí a sečte.
4. **Varianta H1 někdy neměla co opakovat.** Zápis, na kterém `kill -9` dopadl, mohl obsahovat jen `Sent` a `Outcome`; bez odpovědi pak nezůstalo žádné přijetí, nebo jen takové, které se do logu nedostalo. Na XFS a btrfs běh skončil za 0,4 s před přehráváním a skript zahodil stderr potomka, takže neřekl proč. Mimo VM, jen s `kill -9`, to nastalo ve 24 z 60 pokusů; start přitom neselhal nikdy. První potomek H1 teď jen přijímá, takže každá zapsaná dávka má přijetí, a skript vypíše, co potomek řekl. Hlídá to test `h1::a_kill_after_any_write_leaves_an_accept_to_repeat` (20 zabití) v kroku `test-acceptlog`.

## 7. Co test neověřuje

- Chování konkrétního FS při výpadku testem LazyFS: ten simuluje jen ztrátu nesynchronizovaných dat a utržené zápisy nad svou cache. Ext4, XFS a btrfs s `nodatacow` pokryl `dm-log-writes` (kapitola 6), ale jen nad accept logem a outboxy:
  - body jsou jen FUA zápisy a odpovědi klientům, ne ostatní flush bez FUA a ne stavy mezi nimi; přeuspořádání zápisů mezi dvěma body nepřehrává;
  - `powerloss_step` kontroluje přijetí (mutace v outboxech), ne `Sent`, `Outcome` ani `meta.projected`; ty kryje jen LazyFS. Commity `main.db` kontroluje `WAL=1`, ale samostatně, s jedním tenantem a bez logu;
  - jedna zátěž (2 potomci, `KILL_AT=60`, `END_AT=200`), na každém FS jen pár běhů;
  - varianta H1 jen s jedním bodem zabití (`acceptlog-after-write:60`), jedním až třemi opakovanými klíči a výpadkem jen v posledním bodu před značkou `h1`; po výpadku H1 už žádný potomek nepřijímá.
- `torn-op` cílí jen na první segment potomka; utržené zápisy do WAL `outbox.db`/`main.db` test nevkládá (SQLite má vlastní kontrolní součty WAL).
- Záloha je uzel přesunutý stranou, ne kopie běžícího uzlu (`admin::backup_into`); obnova z ní je ale kód `musubi-syncd restore` (`datadir::restore`).
- Jen 4 vlákna a 16 tenantů na jednom uzlu, zátěž pod limity `max_write`.
- Test celého uzlu (kapitola 5a): jen Google, jen vytváření událostí, jeden tenant; scénáře `rsvp_*` a `organizer_*` čekají na K8.
