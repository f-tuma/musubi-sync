# Fáze 3: test výpadku napájení (K2)

## 1. Otázka

Plán, kapitola 9 a K2: přežije accept log s outboxem a promítnutím skutečnou ztrátu nesynchronizovaných dat, nejen `kill -9`? Které řádky tabulky z kapitoly 3.2 při výpadku nastávají? Zastaví se někdy start po běžném výpadku, nebo se odřízne potvrzená dávka?

## 2. Rozsah

- Nástroj: **LazyFS** (FUSE), commit `3edad01aa936b81fed9bd64e47e725fc5ef6c977` (main z 12. 11. 2026), tarball ověřený SHA-256 `9c5004c4f704f059120daa2934a38a45002bda67ebd9e2d16a066a3499f5959d`; závislosti libpcache stejně připnuté (toml11 v3.7.1, spdlog v1.10.0). Build: `scripts/powerloss/build-lazyfs.sh` do prázdného adresáře mimo repozitář, nic nestahuje bez kontroly hashe.
- Souborový systém pod LazyFS: lokálně ext4 (`/tmp`), v CI ext4 hostovaného runneru. LazyFS drží vlastní page cache nad ním, takže výsledek nezávisí na FS pod ním; chování konkrétních FS (ext4, XFS, btrfs s `nodatacow`) ověří až `dm-log-writes` (kapitola 6).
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

`scripts/powerloss/dm-log-writes.sh <ext4|xfs|btrfs> <testovací binárka> <replay-log>` (**nespuštěno**; spouští koordinátor ručně podle kapitoly 9: při přijetí změn `acceptlog` a před K11). Postup ve VM (`virtme-ng` nebo libvirt, root):

1. Ve VM: `dmsetup`, `losetup`, `mkfs.ext4`/`mkfs.xfs`/`mkfs.btrfs` a `replay-log` z xfstests (`src/log-writes/`, `make`).
2. Mimo VM nebo v ní: `cargo test --release -p musubi-store-sqlite --features crash-points --test powerloss --no-run`; binárka je `target/release/deps/powerloss-*`.
3. `scripts/powerloss/dm-log-writes.sh ext4 <binárka> <replay-log>`, totéž pro `xfs` a `btrfs` (mount s `nodatacow`).

Skript založí uzel na zařízení `log-writes`, potomek přijímá až do `acceptlog-after-sync:$KILL_AT`, `kill -9`, druhý potomek (start obnoví konec z page cache, varianta „kill, restart, opakování") do `acceptlog-after-sync:$END_AT`, `kill -9`. Pak přehraje log ke každému FUA zápisu (každý `fdatasync` logu i WAL), připojí kopii a pustí `powerloss_step`: start nesmí selhat, žádný klíč ani pozice dvakrát, mutace nalezená v jednom bodě je ve všech pozdějších, v posledním bodě je každé potvrzené přijetí. Vypíše počet bodů a stavy konce logu (`TailState`) po řádcích.

## 7. Co test neověřuje

- Chování konkrétního FS při výpadku (přeuspořádání zápisů v zařízení, metadata adresářů): LazyFS simuluje jen ztrátu nesynchronizovaných dat a utržené zápisy nad svou cache. To pokryje `dm-log-writes` (kapitola 6), zatím nespuštěné.
- `torn-op` cílí jen na první segment potomka; utržené zápisy do WAL `outbox.db`/`main.db` test nevkládá (SQLite má vlastní kontrolní součty WAL).
- Záloha je uzel přesunutý stranou, ne kopie běžícího uzlu (`admin::backup_into`); obnova z ní je ale kód `musubi-syncd restore` (`datadir::restore`).
- Jen 4 vlákna a 16 tenantů na jednom uzlu, zátěž pod limity `max_write`.
- Test celého uzlu (kapitola 5a): jen Google, jen vytváření událostí, jeden tenant; scénáře `rsvp_*` a `organizer_*` čekají na K8.
