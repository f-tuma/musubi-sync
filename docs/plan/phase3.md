# Fáze 3: Zápisy — implementační plán

Stav: návrh plánu, 29. 11. 2026. Vychází z [návrhu architektury, revize 7](../architecture/proposal.md) (kapitoly 3.5, 4.3, 4.4, 5.1, 5.5, 6, 11.1, 12.5, 14.6), z [plánu fáze 1](phase1.md) (kapitola 3.3, tvar operací outboxu), z [plánu fáze 2](phase2.md) (kapitoly 3.8 a 3.9), z [storage.md](../research/phase0/storage.md) (sekce 4.5.2, doporučení 3), z [providers.md](../research/phase0/providers.md) (O4–O8, G11, G13, I1, I2, T9), z [calcard.md](../research/phase0/calcard.md) (vrstva záplat) a ze živých zpráv fáze 2 ([live-k10.md](../research/phase2/live-k10.md), [live-k13.md](../research/phase2/live-k13.md), [live-icloud.md](../research/phase2/live-icloud.md), [live-google-tasks-people.md](../research/phase2/live-google-tasks-people.md)). Co není ověřené, je označeno **(neověřeno)**. Rozhodnutí vlastníka z 29. 11. 2026 (kapitola 5.1 návrhu) plán neotevírá. Otevřené otázky návrhu plánu vlastník rozhodl 29. 11. 2026. Odpovědi jsou zapracované do kapitol a záznam je v kapitole 12.5. Plán mění dvě místa návrhu architektury mechanicky a tento PR je upravuje: kapitola 3.5 bod 2 (stav „odesláno" jde přes accept log, ne přes zápis s plným fsync do `outbox.db`) a tabulka v kapitole 4.3 (`outbox.db` se `synchronous=NORMAL`, trvanlivost dává accept log).

## 1. Cíl a kritéria hotovosti

Fáze 3 dává primitivu zápisy: aplikace pošle mutaci entity, jádro ji trvale přijme a doručí na **jedno** umístění u Googlu (Calendar, Tasks, People) nebo u DAV (obecný profil a iCloud). Zápis je podmíněný, konflikt se sloučí po polích, nejistý výsledek se řeší pozorováním a po pádu nevznikne duplicita. Přijetí jde přes sdílený accept log uzlu v prostém souboru (rozhodnutí vlastníka 29. 11. 2026).

Vstupní podmínka z kapitoly 11.1 návrhu (změřené přijetí pod souběhem) splněná není a vlastník ji z brány fáze 3 přesunul: cíl latence přijetí (p99 pod 10 ms při 16 tenantech, pod 20 ms během importu téhož tenanta) je **kritérium vydání 1.0** na referenčním stroji s diskem s PLP. Fáze 3 ho měří a hlásí (benchmark Z1), ale nehlídá jako bránu.

| Kritérium | Kde se dokazuje |
| --- | --- |
| přijetí přes sdílený accept log v prostém souboru s group commitem; potvrzení až po `fdatasync` | testy `musubi-store-sqlite::acceptlog`, K0 |
| záznam o potvrzení dávky N zapsaný s daty dávky N+1 pod jejich `fdatasync`, bez druhého `fdatasync` na cestě potvrzení; poškozená potvrzená dávka zastaví start, utržený nepotvrzený konec se odřízne | test poškození (`acceptlog_corruption`), počítadlo `fdatasync` na dávku, K0; výpadek napájení K2 |
| obnova ze starší zálohy (log napřed před obnoveným outboxem, log chybí, log pozadu) uzel nezastaví nebo skončí typovanou chybou `restore` a žádnou pozici nepoužije znovu | `acceptlog_restore` (K0), `restore_older_backup` (K9) |
| po obnově logu je ponechaný konec trvalý dřív, než ho kdokoli potvrdí; outbox napřed před logem zastaví start | `acceptlog_flush_after_recovery`, `acceptlog_outbox_ahead` (K0); varianta K2 |
| rotace logu po segmentech; okno deduplikace klíčů idempotence přežije rotaci | test `acceptlog_rotation` (opakovaný požadavek před rotací a po ní dostane stejnou pozici), K0 |
| trvanlivost potvrzeného přijetí při výpadku napájení | test výpadku napájení (LazyFS v nightly, `dm-log-writes` ručně ve VM), K2 |
| `kill -9` a pevné body pádu v accept logu, aplikátoru a promítnutí: žádné ztracené ani zdvojené přijetí | `cargo test -p musubi-store-sqlite --test accept_crash`, K0 a K3 |
| soubor outboxu `outbox.db`, jediný zapisovatel outboxu, promítnutí s vodoznakem `meta.projected`, replay jako první při otevření | testy `musubi-store-sqlite` a `musubi-engine`, K3 |
| čtení vlastních zápisů z fronty aplikátoru (přijato, ještě ne v `outbox.db` ani v `main.db`) | test `read_your_writes` s pozdrženým aplikátorem, K3 a K9 |
| mutace entity (vytvoření, úprava, smazání; série a jeden výskyt) pro události, úkoly a kontakty | konformační sada se zápisovými scénáři proti falešnému Googlu, falešnému DAV a Radicale, K10 |
| doručení na jedno umístění: podmíněný zápis nad posledním surovým stavem, ozvěna v deltě je no-op | scénáře `write_echo`, K7 a K10 |
| konflikt (`412`, u People `400 failedPrecondition`): třícestné sloučení po polích, záznam o konfliktu | scénáře `write_conflict_*`, K7 a K10 |
| nejisté vytvoření a nejistá úprava pro Google i DAV a pro všechny tři druhy: pozorování, žádné slepé opakování | scénáře `write_uncertain_*` s chybou „timeout po commitu" ve falešných serverech, K5, K6, K10 |
| RSVP a změny organizátora (Google, CalDAV) | scénáře `rsvp_*` a `organizer_*`, K8; zpráva T9 |
| režie jádra u zápisu potvrzeného poskytovatelem p95 pod 150 ms a medián pod 50 ms, nejvýš 2 požadavky na zápis, proti falešným serverům s odezvou podle K11 | benchmark Z2, K10; živý celkový čas hlásí každá živá kontrola (K11), není brána |
| žádná duplicita při pádu: `kill -9` celé binárky během zápisové zátěže | crash test `crash_write` (`musubi-syncd`), K10 |
| crash test replaye: mezi krokem 1 promítnutí a replayem přijde stránka příjmu měnící entitu; u poskytovatele nevznikne kopie bez umístění ani duplicita | crash test `crash_replay`, K10. Varianta „úprava pravidla" čeká na fázi 5 (pravidla), kapitola 11.3 |
| živý test T9 před RSVP a změnami organizátora | zpráva `docs/research/phase3/live-t9.md`, před přijetím K8 |
| živá kontrola zápisů u Googlu a iCloudu (jen do objektů, které test sám založí) | T13, T14, K11 |
| kontrakt adaptéru rozšířený aditivně (v0.1) a hlídaný testem zmrazení | `contract_freeze` s novým modulem `write.rs`, `contract_additive`, K12 |
| latence přijetí změřená a zveřejněná (ne brána) | benchmark Z1, K10; kritérium vydání 1.0 |

Cíle z kapitoly 5.1 návrhu pro čtení platí dál beze změny; zápisy je nesmí zhoršit (B3, B3t a D2 běží v `bench-smoke` dál).

## 2. Workspace

Nový crate nevzniká. Každá nová část má přirozeného vlastníka mezi stávajícími crates:

| Část | Crate a modul | Proč tam |
| --- | --- | --- |
| sdílený accept log uzlu (segmenty, záznam o potvrzení, rotace, deduplikace, obnova) | `musubi-store-sqlite::acceptlog` | je to trvanlivost úložiště; `Storage` ho vlastní stejně jako soubory tenantů |
| `outbox.db`: schéma `OUTBOX_V1`, zapisovatel outboxu (aplikátor), stav doručení | `musubi-store-sqlite::outbox` | druhý soubor tenanta, vedle `tenant.rs` |
| promítnutí, replay, doručovací pracovník, sloučení, překryv nepromítnutých mutací | `musubi-engine::{project, deliver, merge, overlay}` | logika nad rozhraním úložiště, bez SQLite |
| vrstva záplat iCalendar a vCard (raw splice s kontrolou re-parse) | `musubi-ical::patch` | calcard.md, doporučení 1; pravidlo „žádné `to_string()` celého objektu" platí dál |
| zápis Google (Calendar, Tasks, People) | `musubi-google::{provider, tasks, people}` | stejný klient, tokeny a omezovač |
| zápis DAV (`PUT`, `DELETE`, podmínky, profil zápisu) | `musubi-dav::write` | |
| API zápisu (`POST /v1/mutations` a spol.) | `musubi-syncd::write` | |
| zápis ve falešných serverech, chyby „timeout po commitu" a kolize | `musubi-testkit` | |
| harness výpadku napájení | `musubi-testkit` (binárka `powerloss`) a `scripts/powerloss/` | |

Směr závislostí ani tabulka `ALLOWED` v `dependency_direction.rs` se nemění. `musubi-engine` dál nezávisí na `musubi-store-sqlite` ani na adaptérech (jen dev-závislost).

Kontrolní součet záznamů logu: spike má vlastní CRC-32 (`spikes/storage-bench/src/acceptgc.rs`, `crc32`). Produkční kód převezme stejný polynom jako tabulkovou funkci (slice-by-8) v `acceptlog`, aby skenování utrženého konce vešlo do rozpočtu Z6. **Rozhodnuto 29. 11. 2026:** zůstává CRC-32 bez nové závislosti; formát nese verzi v hlavičce segmentu.

## 3. Přijetí: sdílený accept log

Vychází ze spiku `filelog` (storage.md 4.5.2). Spike (režim `filelog` v `spikes/storage-bench/src/acceptgc.rs`, soubor `accept-log.log`) ověřil formát a obnovu po `kill -9`; čte celý log do paměti a nedělá rotaci, okno deduplikace, záznam o potvrzení ani test výpadku napájení a po obnově log nesynchronizuje, když nic neodřízne (`acceptgc.rs`, `sync_all` jen po odříznutí). To dodává fáze 3.

### 3.1 Soubory a formát

```
<accept_log_dir>/                 výchozí <data>/accept-log/
  .lock                           zámek (flock), drží ho uzel i `restore`
  seg-<first_pos:020>.log         hlavička segmentu, záznamy dávek a záznamy o potvrzení, v posledním segmentu za nimi případně rezerva z nul
```

Soubor `.commit` vedle segmentu není: záznam o potvrzení leží v témže souboru, aby ho pokryl `fdatasync` další dávky (rozhodnutí 8, kapitola 12.5).

- **Zámek:** `accept_log_dir` může ležet mimo datový adresář (R13), proto má vlastní `.lock`. Uzel i `musubi-syncd restore` ho berou spolu se zámkem datového adresáře a bez něj nezačnou.
- **Hlavička segmentu:** magické číslo, verze formátu, `log_id` (náhodné u64, vznikne se založením logu a je stejné ve všech segmentech), `seg_id` (náhodné u64, nové pro každý segment), `first_pos` a CRC-32 hlavičky. Zapíše se a synchronizuje při založení segmentu, dřív než do něj jde první záznam: soubor `.log.tmp` s hlavičkou a rezervou, `fdatasync`, přejmenování, `fsync` adresáře. Pod jménem segmentu tak nikdy neleží jen část hlavičky. `control.db` drží `meta.accept_log_id`; segment s jiným `log_id` zastaví start.
- **Hlavička každého záznamu:** délka (u32), CRC-32, typ (`Data` nebo `Commit`), příznaky `batch_end` (poslední datový záznam dávky) a `write_end` (poslední záznam jednoho volání `write`) a `w` (u32, pořadí zápisu v segmentu: s každým voláním `write` vzroste o 1, nový segment začíná od 0). **CRC pokrývá všechno za sebou: délku, typ, oba příznaky, `w` i obsah.** Výchozí hodnota CRC se odvodí z `log_id` a `seg_id`, takže záznam z jiného logu nebo z jiného segmentu (staré bloky smazaných souborů) CRC neprojde.
- **CRC-32 bez nové závislosti:** tabulková varianta (slice-by-8) v `acceptlog` místo bitové funkce ze spiku. Na skenování utrženého konce to stačí, Z6 to měří.
- **Rezerva z nul.** Na ext4 a XFS drží aktivní segment za posledním záznamem zapsané nuly (`ROOM`, 1 MiB). Zápis, který soubor prodlouží, čeká tam na dva flushe disku (data a metadata), zápis přes už zapsané nuly na jeden. Nuly se opravdu zapisují: `fallocate` jen rezervuje bloky a první zápis do nich mění metadata, takže by flush neušetřil. Jinde (btrfs zapisuje vždy na nové místo) rezerva není a segment roste připojováním. Další souborový systém se přidá, až ho někdo změří.
  - První rezerva vzniká s hlavičkou segmentu pod jejím `fdatasync`. Další krok zapisovač přidá, když zbývá méně než polovina a 100 ms nepřišel žádný příkaz, a dá mu vlastní `fdatasync`. Příkaz, který přijde během něj, na něj počká, nejvýš jednou za polovinu rezervy. Pod zátěží bez takové pauzy se rezerva spotřebuje a segment dál roste jako bez ní.
  - Plný disk při přidávání rezervy není chyba logu, protože všechny záznamy do té chvíle jsou trvalé: soubor se vrátí na původní délku a segment pokračuje bez rezervy. Další zápis dávky se chová jako jindy.
  - Rezerva se odřízne při zavření, při rotaci (před zapečetěním) a při obnově. Zapečetěný segment ji nikdy nemá.
  - Cena je místo a zápis navíc: nejvýš 1 MiB na uzel a každý bajt logu zapsaný dvakrát.
  - Délka souboru proto na ext4 a XFS neříká, kde data končí. Konec dat najde jen čtení záznamů odpředu (kapitola 3.2). Nula v délce záznamu nikdy neprojde, takže rezerva se za záznam nezamění. Segmenty se nerecyklují.
- **`w` nepřeteče:** segment má nejvýš 64 MiB a záznam aspoň desítky bajtů, takže zápisů je v segmentu méně než 2²¹. Zapisovač to hlídá `assert!` (ne `debug_assert!`) před každým zápisem.
- **Datový záznam** (jako spike): pozice (u64, globální), první pozice dávky, tenant, druh příkazu (`Accept`, `Sent`, `Outcome`; ve spiku `Accept`, `Sent` a `Result`), id doručení nebo tělo mutace, klíč idempotence a hash požadavku. **Příznak konce dávky ze spiku zůstává:** pro poslední dávku je to jediná hranice, kterou obnova má. Pozice potvrzeného nebo aplikovaného záznamu se nikdy znovu nepoužije. Pozici odříznutého záznamu (nikdy nepotvrzeného ani aplikovaného, kapitola 3.2) uzel použít smí.
- **Záznam o potvrzení `C(N)`** (pevná délka): první a poslední pozice dávky N a CRC-32 všech bajtů záznamů dávky N v souboru. **`C` nepatří k žádné dávce:** nemá `batch_end` a hranice dávek určují jen datové záznamy. Tvrdí, že dávka N je trvalá a potvrzená, a proto se smí zapsat až poté, co `fdatasync` pokrývající dávku N vrátil Ok.
- **Velikost dávky a zápisu:** dávka má nejvýš 256 záznamů (jako spike) a nejvýš 4 MiB **(neověřeno, K0 ověří proti limitu těla mutace v API, 1 MiB)**. Další záznam, který by mez překročil, otevře novou dávku. Největší zápis je tedy `max_write` = délka `C` + 4 MiB. Další dávku tvoří příkazy, které přišly během `fdatasync` předchozí dávky.
- **Pořadí zápisů (jeden zapisovač, sekvenčně):** zápis `W(N+1)` = `C(N)` + záznamy dávky N+1 v jednom volání `write`, potom jeden `fdatasync`. Záznam o potvrzení dávky N tak pokryje `fdatasync` dávky N+1 a na dávku připadá **jeden** `fdatasync`, stejně jako ve spiku. První dávka segmentu před sebou žádné `C` nemá.
- **Potvrzení se nemění:** odpověď na dávku N odchází po `fdatasync`, který dávku N udělá trvalou (pokrývá `W(N)`). Potvrzení na záznam o potvrzení nečeká. Záznam slouží jen obnově, aby rozlišila „potvrzená dávka je poškozená" od „nepotvrzený konec je utržený" (kapitola 3.2).
- **Nečinné vyprázdnění:** když po potvrzení dávky N nepřijde během okna skupiny (`commit_idle`, výchozí 1 ms **(neověřeno, K0 ho nastaví podle Z4)**) žádný příkaz, zapisovač zapíše samostatné `C(N)` jako vlastní zápis a zavolá `fdatasync`. Na cestě potvrzení dávky N to není. Příkaz, který přijde během tohoto `fdatasync`, na něj počká nejvýš jednou. Platí to jen pro řídký provoz a Z4 to měří. Když příkaz přijde dřív, než se samostatné `C(N)` zapíše, odejde `C(N)` s jeho dávkou.
- **Příkaz, na který nikdo nečeká** (`submit_later`): zapisovač ho drží v paměti s rezervovanou pozicí a zapíše ho v dávce s nejbližším příkazem, na který někdo čeká, nejpozději za 1 s (`LATER`) a při zavření logu. Pozice v logu na sebe dál navazují a nic s vyšší pozicí se nezapíše dřív, takže potvrzený příkaz dokazuje i všechny držené před ním. Výpadek nebo `kill -9` držený příkaz ztratí, proto ho volající smí použít jen tam, kde totéž dokazuje jiný trvalý záznam (kapitola 4.1). Formát ani obnova se nemění: příkaz, který se nezapsal, v logu nezanechá stopu a jeho pozice nebyla potvrzená ani aplikovaná. Aplikátor ho dostane až po `fdatasync`, takže prořezávání, záloha ani přidělování úloh nestojí na záznamu, který na disku není.
- **Zapečetění segmentu při rotaci:** samostatné `C` poslední dávky, odříznutí rezervy a `fsync`, teprve potom nový segment (hlavička s rezervou, `fdatasync`, `fsync` adresáře). Prázdný segment se nerotuje (kapitola 3.3), takže každý segment kromě posledního obsahuje aspoň jednu dávku a končí platným `C` své poslední dávky.
- **Chyba zápisu je fatální:** chyba `write` (včetně krátkého zápisu, `ENOSPC`, `EIO`) i chyba `fdatasync` za běhu nejsou opakovatelné. Jediná výjimka je plný disk při přidávání rezervy (výše). Uzel přestane přijímat a skončí, nepotvrzené dávky dostanou chybu. Opakovaný zápis po chybě by nechal v souboru smetí, za kterým by ležely pozdější platné zápisy, a příští obnova by falešně zastavila start. Po restartu obnova utržený konec odřízne (kapitola 3.2). Opakovaný `fsync` po chybě nic nezaručuje (po vzoru PostgreSQL po „fsyncgate") **(neověřeno pro btrfs, ext4 i XFS; chování kernelu po chybě zápisu se mezi verzemi liší)**.
- Pod souvislou zátěží je počet `fdatasync` roven počtu dávek, k tomu jen nečinná vyprázdnění, přidání rezervy v klidu a zapečetění při rotaci. Držený příkaz přidá vlastní `fdatasync` jen tehdy, když za 1 s nepřijde žádný jiný. Test v K0 to hlídá počítadlem (kapitola 12.2, Z4).

### 3.2 Obnova při startu (selhává zavřeně)

**Model chyb:** výpadek napájení zachová všechno, co pokryl dokončený `fdatasync`. Z posledního zápisu `W_last`, jehož `fdatasync` nedoběhl, může přežít libovolná podmnožina stránek (ne nutně začátek). Zbytek jsou nuly, nebo při `data=writeback` staré bloky smazaných souborů. Za posledním trvalým zápisem leží nejvýš `W_last` a rezerva z nul; `W_last` může ležet v rezervě, za ní, nebo přes její konec. Z nedokončeného přidání rezervy mohou zbýt jen nuly nebo jejich část. Disk musí dodržovat FLUSH a FUA; disk, který potvrdí zápis z volatilní cache a pak ho ztratí, je mimo model (R1). Poškození už trvalých dat médiem nebo souborovým systémem do modelu výpadku nepatří. Obnova ho přesto zastaví všude, kde má důkaz, že data byla potvrzená, a nikdy je tiše neodřízne.

**Klíčový fakt:** zapisovač pošle zápis `w+1` až poté, co `fdatasync` zápisu `w` vrátil Ok. **Platný záznam z pozdějšího zápisu tedy dokazuje, že všechny dřívější zápisy byly trvalé a jejich dávky potvrzené.**

1. Segmenty se projdou vzestupně. Musí mít stejné `log_id` jako `control.db` a navazovat na sebe pozicí; díra zastaví start. Každý segment kromě posledního musí mít platnou hlavičku, být bez poškození a končit platným `C` své poslední dávky, jinak se start zastaví. Zapečetění i odříznutí rezervy předchází založení dalšího segmentu, takže při výpadku napájení tento stav nevznikne; nuly za zapečetěným segmentem start zastaví taky. **Poslední segment s utrženou nebo nulovou hlavičkou je prázdný:** hlavička se synchronizuje dřív než první záznam, takže za ní nic potvrzeného být nemůže.
2. Poslední segment se čte po záznamech. U každého platného `C(N)` musí sedět rozsah pozic a CRC dávky N. Neshoda zastaví start: `C(N)` vzniklo až po `fdatasync` dávky N, takže dávka byla potvrzená a teď je poškozená.
3. Na prvním místě `o`, kde záznam neprojde (špatná délka, CRC, nuly, porušené pořadí pozic nebo `batch_first`), obnova určí zápis, do kterého `o` patří. Je-li poslední platný záznam `L` před `o` označený `write_end`, je to `w_d = w(L) + 1`, jinak `w_d = w(L)`. Jsou-li za `o` až do konce souboru jen nuly, žádný záznam v nich není a hledání se vynechá. Jinak za `o` hledá platné záznamy (posun po bajtech, platné CRC, známý typ a pozice nad pozicí `L`). Seed CRC vyřadí bloky jiných segmentů a logů, podmínka na pozici zbytek. CRC kandidáta na každém posunu se skládá z CRC prefixů konce spočítaných jednou (CRC je lineární), takže sken je lineární v délce konce, ne v délce konce × délce kandidáta (Z6).
   - **Najde záznam s `w > w_d`**: zápis `w_d` byl trvalý, poškozený bajt leží v potvrzených datech a **start se zastaví** (`DamagedAckedBatch`). Patří sem i poškozené `C(N)` uprostřed souboru, za nímž následuje další zápis.
   - **Nenajde nic, nebo jen záznamy téhož zápisu `w_d`**: místo `o` leží v utrženém posledním zápisu a následuje **odříznutí**. **Místo odříznutí `k` leží hned za posledním platným datovým záznamem s `batch_end` před `o`** (bez takového záznamu hned za hlavičkou segmentu). `C` nepatří k žádné dávce, takže platné `C(N)` za koncem dávky N se odřízne spolu s utrženým zápisem. Dávka N zůstane celá a zapečetění (bod 7) zapíše `C(N)` znovu. Zbytek posledního zápisu se zahodí, i když obsahuje celé platné záznamy: jeho `fdatasync` nedoběhl, takže z něj nic potvrzené nebylo.
4. **Mez utrženého konce:** od `k` do konce souboru smí být nejvýš `max_write` + délka `C` bajtů (jeden nedokončený zápis a nejvýš jedno trvalé `C` za koncem poslední dávky), a to včetně nul rezervy; `ROOM` a `C` se do meze vejdou, hlídá to překlad. Delší úsek za `k` zastaví start (`TailTooLong`): takový konec výpadek napájení nevytvoří, takže jde o ztrátu potvrzených dat na úrovni souborového systému. Mez zároveň omezuje skenování v bodě 3 na jeden zápis.
5. **Poslední dávka bez záznamu o potvrzení se neodřízne, pokud je neporušená.** Byla trvalá a potvrzená, jen `C` se ještě nezapsalo (výpadek před dalším zápisem nebo před nečinným vyprázdněním). Neporušená znamená: všechny záznamy mají platné CRC, pozice navazují na předchozí dávku, `batch_first` je shodné, záznamů je nejvýš 256 a poslední má `batch_end`. **U této dávky obnova stojí jen na CRC záznamů a na hranicích dávky.** Neúplná dávka (bez `batch_end`) je utržená, a tedy nepotvrzená: kdyby `fdatasync` jejího zápisu doběhl, byla by celá. Odřízne se podle bodu 3. Ponechat neporušenou dávku, která potvrzená nebyla (soubor přežil celý, ale `fdatasync` nedoběhl, typicky po `kill -9`), je bezpečné jen díky bodu 7: klient odpověď nedostal a opakovaný požadavek se stejným klíčem dostane původní pozici až poté, co je dávka trvalá.
6. Start dál zastaví:
   - chyba čtení kromě chybějícího adresáře;
   - záznam s pozicí nad `meta.restored_at_pos` pro tenanta, kterého control plane nezná ani nemá jako smazaného (kapitola 3.4);
   - **outbox tenanta, jehož `meta.applied` je nad hlavou logu** (`OutboxAheadOfLog`, proposal 5.1). Obnova proto při startu přečte `meta.applied` z `outbox.db` každého tenanta bez náhrobku (jen ke čtení, soubor hned zavře);
   - outbox tenanta, jehož `meta.applied` je pod pozicí před začátkem nejstaršího segmentu;
   - **hlava logu pod `meta.restored_at_pos` z `control.db`** (log je starší, než s jakým obnova počítala; kapitola 3.5);
   - stejný klíč idempotence téhož tenanta ve dvou záznamech `Accept`, které tenant ještě neaplikoval (pozice nad jeho `meta.applied` a nad `meta.restored_at_pos`), nebo klíč nepřehraného záznamu, který `outbox.db` už má u jiné pozice. Starší výskyt pod `meta.applied` je v pořádku: klíč vyřízené mutace se po okně deduplikace smí použít znovu (kapitola 3.3).

   Záznamy s pozicí do značky obnovy `meta.restored_at_pos` se proti control plane nekontrolují ani nepřehrávají (kapitola 3.5).
7. **Vyprázdnění a nový segment před čímkoli dalším.** Po odříznutí (`set_len(k)`) obnova zapečetí poslední segment: má-li dávku, zapíše `C` jeho poslední dávky a zavolá `fdatasync`. Tím je trvalý i ponechaný konec, který po `kill -9` přežil jen v page cache. Prázdný poslední segment (bez dávky nebo s utrženou hlavičkou) smaže. Pak založí nový segment s novým `seg_id` (hlavička, `fdatasync`, `fsync` adresáře). Zápis tak nikdy nepokračuje za místem odříznutí ve starém segmentu a `w` začíná v novém segmentu od 0. **Teprve potom** běží replay a API obslouží první požadavek nebo opakování.
8. Další pozice je `max(hlava logu, meta.restored_at_pos, meta.applied všech outboxů) + 1`. Díky bodu 6 a pravidlu z kapitoly 3.5 je maximum vždy hlava logu. Kdyby vyšlo výš, start se zastaví (`PositionInvariant`) a uzel pozice nepřeskočí ani nezopakuje. Uzel pak každému tenantovi přehraje záznamy nad jeho `meta.applied` (ve stejné transakci posune `meta.applied`). Replay je idempotentní. Kontroly z bodu 6 proběhnou při prvním čtení logu, dřív, než se cokoli odřízne nebo zapíše; v paměti po nich zůstanou jen klíče nepřehraných záznamů. Replay pak čte segmenty znovu od nejstaršího, jen ty s nepřehraným záznamem, a drží v paměti nejvýš jeden segment.

**Co zastaví start a co se odřízne.** K2 ověří každý řádek při skutečném výpadku napájení:

| Stav na disku | Výsledek |
| --- | --- |
| poškozený záznam nebo neshoda CRC dávky, kterou pokrývá platné `C` | zastavení |
| poškozený bajt, za nímž je platný záznam pozdějšího zápisu (`w > w_d`) | zastavení |
| ne-poslední segment poškozený, nezapečetěný, s nulami na konci nebo s poškozenou hlavičkou; díra v pozicích mezi segmenty; segment s cizím `log_id` | zastavení |
| úsek za místem odříznutí delší než `max_write` + `C` | zastavení (`TailTooLong`) |
| outbox s `meta.applied` nad hlavou logu; hlava logu pod `meta.restored_at_pos` | zastavení |
| poslední dávka neporušená, `C` chybí | ponechá se (je potvrzená, nebo neškodně celá), synchronizuje se a zapečetí |
| poslední dávka neporušená, `C` za ní utržené (smetí, nuly) | dávka se ponechá, utržené bajty se odříznou |
| utržené `C(N)` na začátku posledního zápisu, dávka N před ním neporušená | `C(N)` a zbytek posledního zápisu se odříznou, dávka N zůstane (bod 5) |
| platné samostatné `C(N)` (nečinné vyprázdnění), za ním utržený `W(N+1)` | odříznutí hned za posledním záznamem dávky N, tedy i `C(N)`; dávka N zůstane a zapečetění zapíše `C(N)` znovu |
| platné `C(N)` na začátku `W(N+1)`, dávka N+1 jen zčásti | dávka N+1 i `C(N)` se odříznou; dávka N zůstane |
| poslední dávka neúplná nebo s chybou CRC, za ní nic platného z pozdějšího zápisu | odřízne se celá |
| neúplný konec souboru (v mezích) | odřízne se |
| za posledním platným záznamem jen nuly: rezerva, nebo zápis, ze kterého nic nepřežilo (v mezích) | odříznou se; poslední dávka zůstane, s `C` i bez něj |
| záznam, který sám končí nulovými bajty, a za ním rezerva | platný; konec dat určuje délka záznamu, ne poslední nenulový bajt |
| nedokončené založení segmentu (`.log.tmp`) | není to segment; recovery ho smaže, než založí nový |
| poslední segment s utrženou nebo nulovou hlavičkou | prázdný, smaže se a založí se nový |
| po `kill -9` ponechaný konec, který byl jen v page cache | ponechá se a `fdatasync` při zapečetění ho udělá trvalým dřív, než ho kdokoli potvrdí |

**Zbytkové riziko (R1):**

- Poškození médiem v posledním zápisu, za kterým ještě žádný další zápis není (dávka potvrzená, `C` nezapsané), obnova nerozliší od utrženého zápisu a dávku odřízne. Okno trvá od potvrzení dávky do dalšího zápisu nebo do nečinného vyprázdnění (`commit_idle` a jeden `fdatasync`).
- Totéž platí pro ztrátu na úrovni souborového systému, která vynuluje nebo zkrátí konec souboru. Bez rezervy zastaví ztrátu delší než jeden zápis mez z bodu 4, jen když po ní zůstane dlouhý konec; čisté zkrácení souboru mez nevidí. S rezervou je to stejné, jen vynulování vypadá jako rezerva.
- **Co prokáže ztrátu potvrzené dávky a co ne** (dávka N vynulovaná, na ext4 a XFS s rezervou, jinde bez ní):

  | Co přežilo | S rezervou | Bez rezervy |
  | --- | --- | --- |
  | `C(N)` nebo jakýkoli záznam pozdějšího zápisu | zastavení (`DamagedAckedBatch`) | stejně |
  | nic za N, ale tenant má N v `outbox.db` (`meta.applied`) | zastavení (`OutboxAheadOfLog`) | stejně |
  | nic za N, ale existuje další segment | zastavení (`DamagedSegment`, díra) | stejně |
  | nic za N a N není aplikovaná | **neprokáže nic, odřízne se** | stejně |
  | víc posledních dávek najednou vynulovaných a žádná aplikovaná, nejvýš do meze z bodu 4 | **neprokáže nic, odříznou se** | stejně |
- Disk, který nedodržuje FLUSH nebo FUA, může ztratit i data pokrytá `fdatasync`. To žádné pravidlo obnovy nevyřeší; je to podmínka nasazení (proposal 4.4).
- Riziko zužuje kontrola z bodu 6: aplikátor obvykle stihne odříznutou potvrzenou dávku zapsat do `outbox.db`, a pak start zastaví `OutboxAheadOfLog` místo tichého odříznutí. Tiché odříznutí zbývá jen tehdy, když se dávka nestihla aplikovat ani v `synchronous=NORMAL` WAL outboxu.
- Při samotném výpadku napájení na disku s FLUSH a FUA návrh potvrzenou dávku neztratí. Náhodná shoda smetí s platným záznamem pozdějšího zápisu (řádově 2⁻³² na zkoušený posun) vede jen k zastavení, nikdy ke ztrátě.

**Náhradní návrh, kdyby K2 našla nesoulad.** Pokud test výpadku ukáže stav, kdy tato pravidla odříznou potvrzenou dávku nebo zastaví start po běžném výpadku, vrátí se K0 k návrhu se dvěma `fdatasync`: samostatný soubor `.commit`, potvrzení až po jeho `fdatasync` a zřetězení dat dávky N+1 se synchronizací `C(N)` ve dvou vláknech. Cenou je druhý `fdatasync` na cestě potvrzení (R1, změří ho Z4). Přechod na tento návrh schvaluje vlastník, protože jde proti rozhodnutí 8.

### 3.3 Rotace a okno deduplikace

- **Rotace:** nový segment, když aktuální přesáhne 64 MiB nebo 1 h (výchozí hodnoty, konfigurovatelné jen v testech). **Segment bez záznamů se nerotuje**, ani po 1 h: časová rotace čeká na první záznam. Nový segment se založí podle kapitoly 3.1 (zapečetění starého, hlavička, `fdatasync`, `fsync` adresáře). Nejnovější segment se nikdy nemaže, takže další pozice je vždy odvoditelná z logu.
- **Mazání segmentu:** smazat jde **jen nejstarší segment** S, a to když platí aspoň jedno:
  - všichni tenanti se záznamy v S nad `meta.restored_at_pos` mají `meta.durable` ≥ poslední pozice S. Tenanti s náhrobkem se nepočítají (kapitola 3.4);
  - poslední pozice S je ≤ `meta.restored_at_pos`: takové záznamy se nikdy nepřehrají (kapitola 3.5).

  `meta.durable` zapisuje zapisovatel outboxu **bariérou trvanlivosti**: jedna transakce se `synchronous=FULL` (v režimu WAL synchronizuje WAL včetně dřívějších transakcí se `synchronous=NORMAL`). Bariéru spouští rotace, ne každé přijetí. Teprve potom `unlink` segmentu a `fsync` adresáře. Aplikátor i kontrola duplicit drží otevřené každý nejvýš `open_outboxes` outboxů (nastavení `open_outboxes`; výchozí podle limitu otevřených souborů procesu, 64 až 1024; asi 6 deskriptorů na outbox, 3 pro zápis a 3 pro čtení), déle nepoužitý se zavře podle LRU. Zavření nedělá checkpoint: `outbox.db-wal` zůstane vedle souboru a je jeho součástí. WAL nad 256 KB ale aplikátor před zavřením podle LRU i bariéra přesunou do souboru a zkrátí na nulu; na čtenáře, který ho drží, nečekají a zkusí to příště. Aplikátor to udělá až po zápisu záznamu, který zavření vyvolal, a jen když nemá co zapisovat; do té doby outbox zůstane otevřený, nejvýš osm takových navíc (devátý jen po dobu zápisu jednoho záznamu), po 3 deskriptorech, s kterými výchozí počet počítá. Když čeká osm a zavírá se další, přesune se po zápisu záznamu největší z nich, ale jen když od posledního přesunu přibylo dost záznamů (16 u WAL těsně nad 256 KB, úměrně méně u většího, jeden od 4 MB), aby přesuny za sebou nezdržely čekající zápisy; jinak se další zavře s WAL, jaký má, a zkrátí ho příští zavření nebo bariéra. Bez toho by WAL rostl bez meze, když si každý commit otevírá outbox znovu: SQLite ho začne psát od začátku jen ve spojení, které předtím udělalo checkpoint. Otevřený outbox drží nejvýš asi 4 MB. Zbylý `-wal` nebo `-shm` bez svého souboru je důkaz ztráty, protože SQLite by ho přehrál do nového souboru: tenant se odmítne stejně jako bez `outbox.db`, uzel bez `control.db` nenastartuje a nový soubor vedle něj nevznikne. `accept-outbox-loss` zbytek přejmenuje na `outbox.db.lost-<sekundy>-wal` a `-shm`, nemaže ho a nepřepíše dřívější (další ztráta v téže sekundě dostane `.1`). Trvanlivost to nemění, protože bariéra synchronizuje celý WAL i po novém otevření. Bariéra, která by zapsala hodnoty, jež v outboxu už jsou, místo commitu synchronizuje WAL přímo: SQLite by jinak nezapsal ani nesynchronizoval nic a hodnoty mohl nechat proces zabitý před synchronizací. Zaostávající tenant tak zdrží mazání všech novějších segmentů, ale díru v logu nikdy nezpůsobí.
- **Okno deduplikace** (24 h, rozhodnuto 29. 11. 2026; kratší jen v testech s pevnými hodinami) nežije v logu, takže rotaci přežije:
  - klíče přijetí jsou v `outbox.db` (sloupec `mutations.idem_key` s unikátním indexem, `accepted_at`, `request_hash`); zapisuje je aplikátor v téže transakci jako mutaci;
  - zapisovač logu drží v paměti jen klíče záznamů, které aplikátor ještě nezapsal (fronta aplikátoru). **Pořadí kontroly:** nejdřív tato množina, potom bodový dotaz do `outbox.db` tenanta, potom tabulka `lost_in_restore` (kapitola 3.5). Klíč z množiny zmizí až po commitu transakce aplikátoru, která ho zapsala do `outbox.db`. Kontrola ho tak najde vždy aspoň na jednom z obou míst;
  - opakovaný požadavek se stejným klíčem a stejným hashem dostane původní pozici a odpověď bez nového záznamu v logu; se stejným klíčem a jiným hashem `422 idempotency_key_reused`;
  - **životní cyklus klíče:** dokud mutace není vyřízená (doručení `pending`, `sent`, `uncertain`, `conflict` nebo `failed` s možností opakování), je klíč obsazený i po 24 h. Zapisovatel outboxu prořezává jen vyřízené mutace (všechna doručení `synced` nebo `cancelled`) starší než okno, a s nimi jejich klíče; mutace, jejichž doručení skončila `conflict` nebo `failed` bez opakování, až `sync.retention_days` po skončení posledního doručení (kapitola 4.2). Prořezání se commituje se `synchronous=FULL`: kdyby ho výpadek napájení vrátil, stál by starý klíč v outboxu proti novému záznamu v logu a start by se zastavil. Teprve potom je stejný klíč nová mutace (dokumentované chování API). Aplikátor tak nikdy nenarazí na porušení unikátního indexu po potvrzení a kontrola duplicitních klíčů při startu (kapitola 3.2, bod 6) s tím počítá.

### 3.4 Smazání tenanta

Mazání má pevné pořadí:

1. `delete_tenant` zapíše do `control.db` náhrobek tenanta (`tenants.deleted_at`). Od té chvíle log pro tenanta nic nepřijme.
2. `Acceptor::release` počká, až aplikátor dokončí rozdělanou práci tenanta, a zavře jeho outboxy. Potom už je nikdo neotevře: záznamy tenanta s náhrobkem aplikátor přeskočí. Bez tohoto kroku by aplikátor mohl otevírat outbox v právě mazaném adresáři a jeho chyba by zastavila log všem tenantům.
3. Teprve potom se smažou soubory tenanta.

Obnova logu záznamy tenanta s náhrobkem přeskočí a podmínka mazání segmentu (kapitola 3.3) ho nepočítá. Náhrobek se smí odstranit až po smazání posledního segmentu s jeho záznamy a po smazání jeho adresáře (se synchronizací `tenants/`). Bez toho by smazaný tenant zastavil start uzlu (pravidlo „neznámý tenant"), nebo by jeho data zůstala na disku bez stopy. Mazání přerušené mezi kroky 1 a 3 dokončí nový požadavek na smazání, nebo příští start uzlu.

### 3.5 Záloha a obnova ze starší zálohy

Pořadí zálohy zůstává `main.db`, potom `outbox.db` (kapitola 4.4 návrhu). `Storage::backup` v `musubi-store-sqlite` (`storage.rs`) to už dělá a `musubi-syncd/tests/backup.rs` na to čeká. Accept log se nezálohuje. Obnova vrací stav k bodu zálohy: mutace přijaté po záloze jsou v seznamu toho, co obnova ztratí (kapitola 4.4 návrhu: „mutace přijaté, ale ještě nedoručené"). **Značka obnovy je povinná část K0.** Bez ní by obnova starší zálohy zastavila start uzlu (kapitola 3.2, bod 6), nebo by uzel znovu použil pozice, které klienti už mají (riziko R9).

**Dnešní kód.** `musubi-syncd backup` volá `POST /v1/admin/backup` běžícího uzlu: `admin::backup_into` (`backup::copy` v `musubi-store-sqlite`) zkopíruje do `<cíl>.partial` nejdřív `control.db` přes `VACUUM INTO` a potom přes `Storage::backup` právě ty živé tenanty, které zkopírovaný `control.db` jmenuje; smazání tenanta a další záloha na běžící zálohu čekají, založení tenanta se během ní odmítne (`409 backup_running`). Zbytek nedokončené zálohy `<cíl>.partial` smaže další záloha do stejného cíle; nic jiného toho jména nesmaže. Potom vše synchronizuje, jako poslední zapíše záznam o dokončení `backup-complete.json` (verze, `backup_log_head`, délka a SHA-256 každého souboru) a adresář přejmenuje na `<cíl>`. Obnova si zálohu ověří dřív, než cokoli zapíše (`RestoreError::Backup`): odmítne zálohu bez záznamu, s chybějícím souborem nebo souborem s jinou délkou či SHA-256, tenanta z `control.db` bez dat i adresář tenanta, kterého `control.db` nezná. `musubi-syncd restore` (`admin::restore` a `datadir::restore` v `musubi-store-sqlite`) plní jen **prázdný** datový adresář pod jeho zámkem, tenanty kopíruje přes `.<id>.restore.new` a `control.db` jako poslední. Nejdřív zapíše a synchronizuje soubor `restore-in-progress`, teprve potom sáhne na log přijetí, a soubor smaže až po přejmenování `control.db`. Dokud soubor existuje, uzel nenastartuje (`StartRefused::RestoreInterrupted`) a stačí obnovu spustit znovu. Ta nejdřív smaže jen to, co obnova píše (`tenants/`, `control.db` s `-wal` a `-shm`, `.control.db.restore.new`), a log přijetí nechá: nad ním vyjde stejné `R` i stejné ztracené klíče. Hned po zápisu značky do logu se `R` a id logu atomicky (dočasný soubor, přejmenování, synchronizace adresáře) zapíší do `restore-in-progress`; nové spuštění maže jen tehdy, když log má pořád toto id a hlavu `R`. Jinak na adresáři běžel uzel, který soubor nezná (starší binárka), a obnova skončí `RestoreError::LogChanged`, aniž by cokoli smazala. Prázdný soubor znamená, že obnova ještě nezapsala nic, na čem by uzel nastartoval. Selže-li nové spuštění po smazání rozepsané obnovy, soubor zůstane. Log uvnitř `tenants/` obnova odmítne (`NotEmpty`). Odložené logy `accept-log.discarded-*` (z `--discard-log`) v adresáři smějí zůstat a obnova je nechá. Uzel také nezaloží nový `control.db`, když `tenants/` obsahuje tenanty nebo log přijetí segmenty (`StartRefused::NoControlDb`). Test: `musubi-store-sqlite/tests/restore_crash.rs` (`kill -9` v každém bodě obnovy a nové spuštění, `kill -9` zálohy) a `musubi-store-sqlite/src/backup_tests.rs` (neúplné zálohy). Testy: `musubi-syncd/tests/backup.rs` (`backup_during_sync_restores_its_state_and_catches_up_without_duplicates`), `musubi-syncd/tests/ops.rs` (`backup_of_a_running_node_restores_into_a_stopped_one`) a `musubi-store-sqlite/tests/storage.rs` (`hot_backup_restores_the_snapshot`).

Po obnově nastane jeden ze tří případů:

- **Log chybí.** To je výchozí stav: log je v `<data>/accept-log/` a obnova jde do prázdného adresáře.
- **Log existuje a je napřed.** Log leží na jiném disku (`accept_log_dir`, R13) nebo ho provozovatel ponechal. Obsahuje záznamy nad `meta.applied` obnovených outboxů i záznamy tenantů, kteří v záloze nejsou, a pod hlavou může mít segmenty už smazané.
- **Log existuje a je pozadu:** jeho hlava je pod `backup_log_head` zálohy nebo pod `meta.applied` některého obnoveného outboxu (starší log ponechaný v `accept_log_dir`, nebo log z jiného uzlu). `restore` skončí chybou `LogBehindBackup` a nic nezapíše: log jen přečte (hlavu a kontroly bodu 6 kapitoly 3.2 spočítá bez zápisu) a řez, zapečetění ani nový segment neudělá. Totéž platí pro log poškozený mimo model pádu (chyba je ta poškození). S přepínačem `--discard-log` se log v obou případech přejmenuje stranou (`accept-log.discarded-<čas>`, nesmaže se) a platí případ „log chybí". Stejně postupuje start uzlu: kontroly bodu 6 proběhnou nad přečteným logem a teprve potom recovery řeže a pečetí.

**Značka obnovy:**

- **Záloha** zapíše do `backup-complete.json` hodnotu `backup_log_head` = maximum z poslední potvrzené pozice logu, přečtené **po** zkopírování tenantů, a z `meta.applied` zkopírovaných outboxů. Samotná potvrzená pozice nestačí: zapisovatel předá dávku aplikátoru dřív, než ji potvrdí, takže zkopírovaný outbox může být před ní. Každý zálohovaný outbox má proto `meta.applied` ≤ `backup_log_head`.
- **Obnova** spočítá značku `R`:
  - když log existuje, spustí nad ním plnou obnovu z kapitoly 3.2 včetně vyprázdnění a nového segmentu (bod 7), ne jen čtení. Hlava je tak trvalá dřív, než se zapíše `R`. Když by obnova zastavila start, zastaví i `restore`, se stejnou chybou. `R` = hlava logu. `restore` pak nevyžaduje prázdný `accept_log_dir` a do `control.db` zapíše `meta.accept_log_id` existujícího logu;
  - když log chybí, je `R` = max(`backup_log_head`, `meta.applied` všech obnovených outboxů) + 2⁴⁰ a `restore` založí prázdný log s novým `log_id`, jehož první segment začíná pozicí `R` + 1. Mezera 2⁴⁰ pokrývá pozice, které uzel potvrdil po záloze a obnova je nezná. `shortcut:` při víc než 2⁴⁰ přijetích mezi zálohou a obnovou by se pozice mohla zopakovat (při 10 000 přijetích za sekundu za 3,5 roku). Kdyby to nestačilo, nahradí mezeru epocha obnovy v horních bitech pozice.
  - `R` zapíše do `control.db` jako `meta.restored_at_pos` (značka uzlu). Do každého obnoveného `outbox.db` zapíše (`mark_restored`) `meta.restored_from` = jeho původní `meta.applied`, `meta.restored_at_pos` = `R` a `meta.applied` = `meta.durable` = `R`. Zapisuje do kopie `.restore.new` před přejmenováním, se `fsync` jako dnes. `meta.durable` = `R` platí, protože `restore` soubory synchronizuje. Invariant `meta.projected` ≤ `meta.applied` zůstává, protože `meta.projected` obnoveného `main.db` je nejvýš původní `meta.applied`.
  - **Záloha bez `backup-complete.json`** (z fáze 2 i každá starší než tento záznam) se odmítne: nejde poznat, jestli je úplná. Obnoví ji jen binárka, která ji vytvořila. Tenant z fáze 2, kterého uzel fáze 3 ještě neotevřel, nemá `outbox.db`; záloha mu založí prázdný. Když ale `main.db` už promítl mutace (`meta.projected` > 0), je chybějící `outbox.db` ztráta dat a záloha skončí chybou, stejně jako když ho uzel při otevření tenanta mezitím založil prázdný (`meta.projected` > `meta.applied`).
- **Záznamy logu nad obnovenou pozicí outboxu se zahodí, znovu se neaplikují** (rozhodnutí 10). Záznamy s pozicí ≤ `R` se obnoveným tenantům nepřehrají, obnova logu je nekontroluje proti control plane, kontrola duplicitních klíčů při startu je vynechá a segmenty celé pod `R` jdou smazat (kapitola 3.3). Záznamy nad `R` jsou přijetí po obnově a přehrávají se normálně.

  **Kompromis, poctivě:** přehrání by bylo na datech lepší, kdyby byl log úplný. Neztratilo by potvrzené a nedoručené mutace a záznamy `Sent` by vedly na `uncertain` a `locate`, bez duplicit. Fáze 3 přesto zahazuje, a to ze dvou skutečných důvodů:
  1. **Neshoda s control plane:** obnovený `control.db` má jiné tenanty, účty a tokeny, než ke kterým se log vztahuje.
  2. **Jednoduchost:** přehrání potřebuje úplný log pro každého tenanta od jeho obnovené pozice. Segmenty se ale mazaly podle `meta.durable` outboxů před obnovou. Ve výchozím rozložení (log v `<data>`, obnova do prázdného adresáře) log navíc vůbec není, takže přehrání by pomohlo jen při logu na jiném disku.

  Argument „promítnutí nad starší `main.db` dá stav, který nikdy neexistoval" je slabý: totéž dělají příchozí změny od poskytovatele. Přehrání je pozdější volba `restore --replay-log` (kapitola 11.2), mimo fázi 3.
- **Okno deduplikace a opakované požadavky:** klíče idempotence žijí v `outbox.db`, takže obnova vrátí k bodu zálohy i okno.
  - **Když log existuje,** `restore` posbírá klíče ze záznamů `Accept` každého obnoveného tenanta s pozicí v (`restored_from`, `R`] a zapíše je do tabulky `lost_in_restore` v jeho `outbox.db`. Opakovaný požadavek s takovým klíčem dostane `410 lost_in_restore`, ne novou mutaci. Doručené vytvoření tak nevznikne u poskytovatele podruhé. Řádky se prořezávají po okně deduplikace.
  - **Když log chybí,** klíče ztracených mutací obnova nezná. Opakovaný požadavek s takovým klíčem je nová mutace s pozicí nad `R`. U vytvoření, které stihlo odejít k poskytovateli, to znamená druhou kopii (nové id umístění), u Googlu, Tasks, People i DAV. API to dokumentuje: okno deduplikace obnovu ze zálohy bez logu nepřežije a po obnově má aplikace nejdřív číst.
- **Potvrzení, která klienti už dostali:** mutace tenanta s pozicí v (`restored_from`, `R`] jsou ztracené, i když je klient má potvrzené.
  - `GET /v1/mutations/{id}` vrátí `410 lost_in_restore` jen pro pozici v (`restored_from`, `R`] tohoto tenanta, která v outboxu chybí. Pozice pod `restored_from` (třeba mutace prořezaná po okně) se chová jako dřív. Pozice v tom intervalu, která patřila jinému tenantovi nebo záznamu `Sent`/`Outcome`, dostane `404`: od prvního záznamu, který log ještě měl (`meta.restored_keys_from` v `outbox.db`), rozhoduje tabulka `lost_in_restore`. Bez logu a pod touto pozicí se neví, čí pozice byla, a vrací se `410`. Id mutace ale dostává jen klient téhož tenanta, takže to nic neprozradí. Nikdy nevrátí jinou mutaci, protože pozice do `R` se znovu nepoužijí.
  - `?after=<position>` s pozicí ≤ `R` je splněné hned: pozice je buď v obnoveném stavu, nebo ztracená.
  - Výchozí revize z doby po záloze je vyšší než obnovená, takže zápis nad ní vrátí `409 stale_revision` s aktuální revizí.
  - Ztracená mutace, která stihla odejít k poskytovateli, se vrátí v deltě jako příchozí změna. **Id entit vytvořených po záloze se nevrátí:** doručené vytvoření se vrátí jako nová entita s novým id. Po `410` má aplikace číst, ne slepě opakovat (dokumentace API).
- Doručení `sent` bez výsledku v obnoveném outboxu se po startu řeší jako `uncertain` (`locate`, kapitola 5.3), stejně jako po pádu.

**Testy:**

- `acceptlog_restore` (K0, `musubi-store-sqlite`): log s přijetími tenantů A a B a se smazaným nejstarším segmentem, outbox A vrácený na starší stav. Bez značky start zastaví. Se značkou start projde, záznamy ≤ `R` se nepřehrají a přijetí po obnově dostane pozici > `R`. Varianty:
  - bez logu: první pozice je `R` + 1;
  - log pozadu: `restore` skončí `LogBehindBackup`, s `--discard-log` platí cesta bez logu a starý log zůstane přejmenovaný;
  - po obnově s ponechaným logem dva restarty za sebou (druhý start nesmí zastavit kontrola duplicitních klíčů);
  - segment celý pod `R` se smaže, i když jeho tenanty obnovený `control.db` nezná;
  - záloha bez `outbox.db` nebo bez záznamu o dokončení: obnova ji odmítne a nic nezapíše;
  - klíč mutace ztracené obnovou (log existuje) dá `410 lost_in_restore`;
  - start s hlavou logu pod `meta.restored_at_pos` zastaví.
- `restore_older_backup` (K9, `musubi-syncd/tests/backup.rs` vedle `backup_during_sync_…`): záloha, potom přijaté a potvrzené mutace, z nichž některé odešly falešnému Googlu, a obnova zálohy do prázdného adresáře. Uzel nastartuje, `GET /v1/mutations/{id}` ztracených mutací vrátí `410 lost_in_restore`, žádná pozice se nezopakuje a doručené objekty se vrátí deltou jako příchozí změny (s novým id entity).
  - Varianta bez logu: opakovaný požadavek se starým klíčem vytvoří novou mutaci s pozicí > `R` a test zdokumentuje druhou kopii u falešného Googlu jako přiznané chování.
  - Varianta s logem v `accept_log_dir` mimo datový adresář a varianta s logem zkopírovaným ze starého datového adresáře do nového: opakovaný požadavek se starým klíčem vrátí `410 lost_in_restore` a u falešného Googlu druhá kopie nevznikne.
- Dnešní kontrola v `backup.rs`, že tenant má v záloze jen `main.db`, se v K3 změní na `main.db` a `outbox.db`.

## 4. Outbox, promítnutí a čtení vlastních zápisů

### 4.1 Cesta mutace

```
API ──► kontrola výchozí revize (zámek tenanta, krátký) ──► zapisovač logu ──► write C(N−1) + dávka N ──► fdatasync
                                                                                                    │
         odpověď 202 s pozicí ◄── překryv tenanta (fronta aplikátoru) ◄────────────────────────────────┤
                                                                                                    ▼
                         zapisovatel outboxu (aplikátor): mutace + doručení + meta.applied, synchronous=NORMAL
                                                                                                    ▼
                         zapisovatel tenanta: promítnutí krok 1 (nová doručení přes zapisovatele outboxu)
                                          krok 2 (main.db: revize, žurnál, umístění, meta.projected)
                                                                                                    ▼
                         doručovací pracovník: Sent přes log ──► adaptér
                                                                                                    ▼
                         main.db: stav poskytovatele + značka potvrzeného doručení ──► klient vidí synced
                                                                                                    ▼
                                          Outcome přes log s další synchronizací, nejpozději za 1 s
```

- **Kontrola výchozí revize** (kapitola 3.5 návrhu, bod 2) musí zahrnout i nepromítnuté mutace. Tenant má krátký zámek přijetí: v něm přečte `rev` entity z `main.db`, porovná s posledním přijatým stavem entity v překryvu, zařadí záznam do zapisovače logu (tím je v překryvu jako „rezervovaný") a zámek pustí. Záplata se skládá a posuzuje (kapitola 5.4) mimo zámek, nad stavem přečteným pod ním; když se entita mezitím změnila, posoudí se znovu už pod zámkem. Na `fdatasync` se pod zámkem **nečeká**, takže group commit přes tenanty zůstává. Dvě přijetí téže entity se stejnou výchozí revizí tak nemůžou projít obě.
- **Id mutace = pozice v logu.** Je globální, rostoucí a nikdy se znovu nepoužije, ani po rotaci (podmínka 4 v kapitole 4.3 návrhu). `outbox.db` ji ukládá jako primární klíč `mutations.pos`.
- **Vytvoření:** id umístění se odvodí deterministicky z (tenant, pozice mutace, cílová kolekce) jako 128bitová hodnota. Vzdálené id z něj: Google událost = base32hex id umístění (26 znaků, `ClientIdRule` Googlu), DAV = `<kolekce>/<id umístění>.ics|.vcf`. Doručení vytvoření s rezervovaným vzdáleným klíčem je už v záznamu `Accept`, takže přežije výpadek s logem.
- **Prozatímní položka:** `placements.item` je dnes `NOT NULL UNIQUE`. Promítnutí vytvoření založí položku s rezervovaným klíčem, prázdným validátorem a naším zakódovaným tělem jako surovou vrstvou (`items.provisional = 1`, `MAIN_V4`). Ozvěna z delty pak najde položku podle `(collection, key)` a jen ji doplní; žádné párování navíc.
- **`Sent` a `Outcome` jdou přes accept log** (stejně jako ve spiku: příkazy `Sent` a `Result`), ne přes samostatný `synchronous=FULL` zápis do `outbox.db`. Tím mají stejnou trvanlivost jako přijetí a sdílejí group commit. Jediný záznam, na který se nečeká, je `Outcome` `synced` doručení se značkou v `main.db` (níže).
- **Doručení odvozená z promítnutí** (krok 1) ve fázi 3 nevznikají: bez pravidel (fáze 5) a bez více umístění (fáze 4) má každá mutace nejvýš jedno umístění, známé už při přijetí. Krok 1 se implementuje (insert-or-ignore podle `(mutace, umístění)`, přednost existujících doručení, rušení čekajících mimo nový výpočet), aby byl tvar replaye hotový a testovaný, ale ve fázi 3 jen přepočítá to, co už v outboxu je. **Pozor pro fázi 5:** odvozená doručení zapsaná se `synchronous=NORMAL` by se při výpadku napájení mohla ztratit, zatímco vodoznak v `main.db` přežije. Fáze 5 je musí poslat přes log nebo bariérou trvanlivosti (riziko R10).

**Proč čtyři synchronizace za sebou a žádná společná.** Co po výpadku napájení zbude, podle posledního dokončeného:

| Po | Zbude | Restart |
| --- | --- | --- |
| 1. přijetí (log) | mutace, doručení `pending` | promítne a pošle |
| 2. promítnutí (`main.db`) | navíc promítnutá entita a její pozice v žurnálu | pošle |
| 3. `Sent` (log) | navíc přesný požadavek, jehož výsledek není známý | `locate`, nikdy slepé odeslání |
| 4. stav poskytovatele a značka (`main.db`) | navíc nový validátor a důkaz `synced`; klient `synced` vidí až teď | nic neposílá ani nehledá, jen doplní `Outcome` |
| `Outcome` (log), nečeká se na něj | navíc konec doručení v outboxu | nic |

- **Promítnutí a `Sent`** jsou ve dvou souborech a požadavek v `Sent` se počítá z potvrzeného promítnutí. Žádná transakce oba nepokryje a souběh obou synchronizací by vyžadoval počítat požadavek z promítnutí, které ještě není potvrzené. Bezpečnost tomu nebrání: `Sent` bez promítnutí replay opraví, protože přijetí je v logu, a pozice žurnálu klienti před synchronizací nevidí (`synchronous=FULL` synchronizuje WAL dřív, než commit zpřístupní čtenářům).
- **Stav poskytovatele a výsledek `synced`** sdílejí jednu synchronizaci. Transakce, která do `main.db` zapíše odpověď poskytovatele, zapíše i značku do `settled_deliveries` (`MAIN_V7`), takže po výpadku existuje buď obojí, nebo nic. Značka platí pro jedno odeslání jednoho doručení: jmenuje pozici mutace (nikdy se nepoužije znovu), umístění a `sent_at` záznamu `Sent`, na který poskytovatel odpověděl. Čte se jen proti řádku outboxu ve stavu `sent` se stejným `sent_at`; jiný zápis, jiné odeslání téže mutace ani pozdější čtení téhož objektu od poskytovatele doručení neukončí.
- **Stavy výsledku `synced`.** *Bez značky* je doručení `sent` a po restartu následuje `locate`. *Se značkou a bez `Outcome` v outboxu* je `synced` pro klienta i pracovníka, ale prořezávání ho dál bere jako nevyřízené a klíč idempotence drží. *S `Outcome` v outboxu* je vyřízené a značku smaže příští zápis značky. Když se `Outcome` ztratí, pracovník ho při příštím průchodu zapíše znovu (`unrecorded`), bez dotazu na poskytovatele.
- **`failed`, `conflict`, `uncertain`** a `synced` bez odpovědi na konkrétní `Sent` značku nemají: na jejich `Outcome` se čeká jako dřív a klient je vidí až po synchronizaci logu.
- **Cesta zpět:** formát logu se nezměnil. Starší binárka odmítne `main.db` se schématem 7 (`SchemaTooNew`), takže návrat znamená obnovu ze zálohy pořízené před povýšením.
- **Pátý:** první zápis do `main.db` po checkpointu, který přenesl celý WAL, synchronizuje i novou hlavičku WAL (SQLite ji potřebuje proti poškození). Malý WAL se přesouvá až 10 minut po prvním nepřeneseném commitu nebo od 8 MB (`phase1.md` 6.5), takže osamocený zápis ho neplatí; platí ho první zápis po takovém checkpointu, a po zavření tenanta, které WAL nad 256 KiB přesunulo.
- **První zápis do kolekce** navíc zařadí potvrzovací čtení (`CONFIRM_WITHIN`, 10 minut), a to je jedna synchronizace `control.db`. Další zápisy do téže kolekce ji neplatí, dokud čtení čeká.

### 4.2 Schéma

`OUTBOX_V1` (nový soubor, vlastní WAL, `synchronous=NORMAL`, zapisuje jen zapisovatel outboxu):

```sql
CREATE TABLE meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);   -- schema, applied, durable, restored_from, restored_at_pos
CREATE TABLE mutations(
  pos INTEGER PRIMARY KEY,            -- pozice v logu, nikdy znovu
  entity BLOB NOT NULL, kind TEXT NOT NULL,
  op TEXT NOT NULL CHECK (op IN ('create', 'update', 'delete')),
  collection BLOB CHECK ((op = 'create') = (collection IS NOT NULL)),  -- cílová kolekce vytvoření
  base_rev INTEGER,
  patch BLOB NOT NULL,                -- kanonická záplata (JSON, K3)
  idem_key TEXT NOT NULL, request_hash BLOB NOT NULL,
  accepted_at INTEGER NOT NULL);      -- čas přijetí ze záznamu Accept, replay ho zopakuje
CREATE UNIQUE INDEX mutations_idem ON mutations(idem_key);
CREATE TABLE deliveries(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  mutation INTEGER NOT NULL, placement BLOB NOT NULL, remote_key TEXT,
  state TEXT NOT NULL,                -- pending | sent | synced | conflict | failed | uncertain | cancelled
  attempts INTEGER NOT NULL DEFAULT 0, sent_at INTEGER, outcome BLOB,
  UNIQUE(mutation, placement));
CREATE INDEX deliveries_due ON deliveries(state, placement) WHERE state IN ('pending','sent','uncertain');
CREATE TABLE lost_in_restore(       -- klíče mutací ztracených obnovou (kapitola 3.5)
  idem_key TEXT PRIMARY KEY, pos INTEGER NOT NULL, restored_at INTEGER NOT NULL);
```

**Stavy doručení.** Doručení vzniká `pending` (aplikace `Accept`, krok 1). Trvalý záznam `Sent` nebo `Outcome` ho posune podle tabulky; záznam, který ve výchozím stavu neplatí, je předběhnutý (zrušením v kroku 1 nebo dřívějším výsledkem) a stav nechá beze změny. `Corrupt` je jen záznam, který nemůže pocházet z tohoto logu: doručení, které outbox nemá, `Outcome` se stavem `pending`, `sent` či `cancelled`, nebo jiný `Outcome` než `failed` u doručení `pending` (výsledek bez `Sent` pracovník nezapisuje, takže ho nic nepředběhne; K7).

| Ze stavu | `Sent` | `Outcome` `synced` | `conflict` | `failed` | `uncertain` |
| --- | --- | --- | --- | --- | --- |
| `pending` | `sent` | `Corrupt` | `Corrupt` | `failed` (odmítnuto před odesláním: `reauth_required`, `missing_scope`, zmizelá kolekce) | `Corrupt` |
| `sent` | `sent` (nové odeslání po `Conflict` nebo po „nic" z `locate`) | `synced` | `conflict` | `failed` | `uncertain` |
| `uncertain` | `sent` (nové odeslání, `resend` aplikace) | `synced` | `conflict` | `failed` | `uncertain` |
| `failed` | `sent` (obnova, kapitola 5.2: `reauth_required` po discovery, která účet vrátí do `Active`; `missing_scope`, když kolekce chybu `missing_scope` už nenese) | – | – | `failed` (platí pozdější důvod: obnovené doručení, jehož umístění mezitím zmizelo, už na obnovu nečeká) | – |
| `synced`, `conflict`, `cancelled` | – | – | – | – | – |

`–` = beze změny. `Sent` zvýší `attempts` a nastaví `sent_at`. `cancelled` nastavuje jen krok 1 (čekající doručení mimo nový výpočet). Krok 1 také vkládá rovnou jako `conflict` doručení mutace, která se při promítnutí už na entitu nedá použít (entitu mezitím smazal nebo změnil příjem): klíč zůstává obsazený, umístění v `main.db` dostane `delivery = conflict` se záznamem v žurnálu a do `conflicts` se zapíše poražená hodnota po polích (smazaná entita: řádek pro každé umístění, které měla; entita, která umístění nikdy neměla, řádek nedostane, protože její mutace potkávají jen sebe navzájem, ne poskytovatele; K7). Existující doručení takové mutace se řídí tím, zda mohlo k poskytovateli dorazit (K7): `pending` a `failed` s důvodem z `REVIVABLE` (`reauth_required`, `missing_scope`) se stanou `conflict` hned; `sent` a `uncertain` dostanou jen příznak `stale` (`outcome.stale`, ostatní obsah výsledku zůstává; drží i přes výsledek `uncertain`) a pracovník je usadí jako `conflict` až po vyřešení: `sent` po `locate` (objekt, který poskytovatel mezitím odebral, nemá co hledat a usadí se hned), `uncertain` po rozhodnutí aplikace (K9). Příznak nic nepřesouvá, takže tabulka výše platí beze změny. Pravidlo „bez umístění = každé umístění, které entita měla“ platí pro fázi 3 (jedno umístění na entitu); fáze 4 musí jmenovat umístění, jejichž doručení prohrálo.

Klíč v `mutations_idem` je obsazený, dokud mutace není vyřízená (každé její doručení `synced` nebo `cancelled`; mutace bez doručení, tedy úprava entity bez umístění, je vyřízená hned); prořezávají se jen vyřízené mutace starší než okno deduplikace (kapitola 3.3). Mutace, jejíž doručení skončilo `conflict` nebo `failed` bez možnosti obnovy, drží klíč déle a denní `Maintain` ji odstraní `sync.retention_days` po tom, co skončilo její poslední doručení (`deliveries.ended_at`, `OUTBOX_V3`; u doručení skončených před touto verzí po migraci). `mutations.edits` (`OUTBOX_V4`) je JSON pole ukazatelů na to, co záplata opravdu mění; `NULL` znamená, že to není známo: u mutací přijatých před touto verzí a u těch, které opakují hodnotu takové mutace, dokud je na cestě (vytvoření mění vždy všechno). `OUTBOX_V1` vzniká v K0 (accept log ho potřebuje pro aplikaci `Accept`, okno deduplikace a značku obnovy), K3 ho jen používá.

`MAIN_V4` (migrace `MAIN_V3` → `MAIN_V4` s daty, test jako u `MAIN_V3` ve fázi 2, `main_v3_migration_redecodes_tasks_once_offline` v `musubi-engine/tests/cases/k12.rs`): `meta.projected` (v `MAIN_V1` jen rezervovaný) začne žít; `items.provisional`; `placements.delivered_hash` (hash kanonického průmětu, který poskytovatel naposledy potvrdil; základ pro třícestné sloučení); tabulka `conflicts(id, entity, placement, field, ours, theirs, base, at, resolved)`. Přesné sloupce zafixuje K1 proti `crates/musubi-store-sqlite/src/schema.rs`.

`MAIN_V7` přidá tabulku `settled_deliveries(mutation, placement, sent_at)` s klíčem `(mutation, placement)`: doručení, která poskytovatel potvrdil a jejichž `Outcome` outbox ještě nemusí mít (kapitola 4.1).

`MAIN_V8` přidá tabulku `pending_exceptions(placement, occurrence, key, entity, mutation, wanted, state)` s klíčem `(placement, occurrence)`: změněné výskyty série, ze kterých náš zápis dělá u poskytovatele samostatné objekty a které ještě nejsou předané ([s3b.md](s3b.md)).

`MAIN_V9` přidá tabulku `refused_deliveries(mutation, placement, outcome)` s klíčem `(mutation, placement)`: doručení, která poskytovatel nebo kontrola před odesláním odmítly natrvalo. Řádek vzniká v téže transakci, která entitě vrátí stav bez odmítnuté úpravy. Čtení proto nikdy neukáže neúspěšnou mutaci s úpravou, která u entity ještě zůstala, a po pádu mezi oběma kroky se výsledek jen dopíše do outboxu. Odmítnutí je konečné, takže platí pro každé odeslání doručení.

### 4.3 Operace úložiště

Šest operací z plánu fáze 1 (kapitola 3.3) se upřesní na tvar s logem. Do `TenantStore` (rozhraní uvnitř workspace, mimo kontrakt adaptéru) přibude:

| Operace | Soubor | Kdo volá |
| --- | --- | --- |
| `AcceptLog::submit(tenant, cmd) -> Ticket` (rezervace pozice) a `Ticket::wait() -> Pos` (po `fdatasync`, který dávku pokryl) | log | API (přijetí), doručovací pracovník (`Sent`, `Outcome`) |
| `AcceptLog::submit_later(cmd) -> Pos` (`Acceptor::record_later`): nečeká na synchronizaci (kapitola 3.1) | log | doručovací pracovník, jen `Outcome` `synced` doručení se značkou |
| `apply_log(&[(Pos, Cmd)])` | `outbox.db` | jen aplikátor; posune `meta.applied` (K0: `Accept`; K3: `Sent`, `Outcome`) |
| `durability_barrier() -> Pos` | `outbox.db` | rotace logu |
| `unprojected(after, limit)` | `outbox.db` (čtení) | zapisovatel tenanta |
| `insert_deliveries(&[DeliveryWrite])` | `outbox.db` | promítnutí krok 1, přes zapisovatele outboxu; insert-or-ignore |
| `project(&ProjectionWrite)` | `main.db` | zapisovatel tenanta; revize, žurnál, umístění, `meta.projected` v jedné transakci |
| `due_deliveries(limit)` | `outbox.db` (čtení) | doručovací pracovník; jen mutace pod `meta.projected` |
| `sent_deliveries(kind)` | `outbox.db` (čtení, index `deliveries_due`) | doručovací pracovník; hledá vytvoření bez odpovědi (kapitola 5.2) |
| `unrecorded()` | `main.db` a `outbox.db` (čtení) | doručovací pracovník; doručení se značkou, jejichž `Outcome` v outboxu chybí |
| `idem_lookup(key)` | `outbox.db` (čtení) | zapisovač logu |
| `mark_restored(dir, r, lost_keys)` | kopie `outbox.db` při obnově (chybějící je chyba) | `musubi-syncd restore` (kapitola 3.5) |

### 4.4 Čtení vlastních zápisů z fronty aplikátoru

Potvrzení předchází řádku v `outbox.db` i v `main.db` (kapitola 3.5 návrhu, bod 3). Fáze 3 to řeší **překryvem** v paměti tenanta:

- Překryv drží pro každou entitu seznam přijatých a nepromítnutých mutací (pozice, záplata, výsledná revize). Plní ho zapisovač logu po `fdatasync` dávky, vyprazdňuje zapisovatel tenanta po commitu `project` s `meta.projected` ≥ pozice. Po restartu je prázdný: replay běží dřív, než API obslouží první požadavek.
- `POST /v1/mutations` vrací `position` (neprůhledný řetězec) a `entity`.
- `GET /v1/entities/{id}` a `GET /v1/mutations/{id}` vrátí promítnutý stav s aplikovanými mutacemi z překryvu (stejná funkce `merge::apply_patch` jako promítnutí, takže výsledek je bajtově stejný jako po promítnutí) a stav doručení `pending`.
- `range`, `changes` a výpisy překryv nečtou (index výskytů nové události neexistuje, dokud se nepromítne). Přijmou `?after=<position>` a počkají, až `meta.projected` pozici dožene, nejvýš 2 s; pak vrátí `503 projection_lagging` s `Retry-After`. Výchozí čekání 2 s rozhodl vlastník 29. 11. 2026. Pozice ≤ `meta.restored_at_pos` je splněná hned (kapitola 3.5).
- `?after=<position>` je v API implementované jako `?position=<position>`, protože `after` je už stránkovací kurzor `GET /v1/entities` (K9).
- Překryv má strop (výchozí 10 000 mutací na tenanta). Nad ním přijetí vrací `503 accept_backpressure`. Hlídá to riziko R12 (import téhož tenanta drží zapisovatele tenanta a promítnutí zaostává).

## 5. Doručení, konflikty a nejistota

### 5.1 Doručovací pracovník

- Budí ho commit `project` (kanál), ne časovač; časovač (15 s) je jen obnova po pádu (kapitola 5.5 návrhu).
- Umístění souběžně, každé sériově; jednotka pořadí je vzdálený zdroj (u DAV celá série). Souběžnost na účet podle `Limits` adaptéru; People navíc 1 na účet (O8: „Mutate requests for the same user should be sent sequentially").
- **Stavové doručení:** pracovník vezme průmět aktuální revize entity, rozdíl proti `delivered_hash` a promítne ho přes `CodecWrite::encode` do posledního surového stavu položky. Několik čekajících mutací téže entity tak odejde jako jeden zápis.
- Před odesláním zapíše `Sent` přes log a počká, až ho `fdatasync` udělá trvalým. Doručení `sent` bez výsledku je po restartu `uncertain`.

### 5.2 Výsledky

| Výsledek adaptéru | Co engine udělá |
| --- | --- |
| `Applied { object, validator, refetch }` | uloží surový stav a validátor z odpovědi (u DAV bez těla v odpovědi jedno `GET`, protože iCloud tělo po `PUT` přepisuje, live-k13.md 4.1: `refetch`, a `validator` z odpovědi se porovná s validátorem dočteného objektu; jiný = souběžná cizí změna, ne náš zápis); `delivered_hash` = průmět; ozvěna v deltě má shodný validátor a je no-op |
| `Conflict { current }` | (`412`; People `400 failedPrecondition`) načte aktuální stav (`current`, jinak `fetch`), zpracuje ho jako příchozí změnu (kapitola 12.4 návrhu) a doručení přepočítá. Třícestně po polích: základ = průmět s `delivered_hash`, vzdálená změna = `lift` aktuálního stavu, naše = entita. Nepřekrývající se pole se sloučí a zápis se zopakuje; u překrývajících vyhrává příchozí změna a do `conflicts` se zapíše poražená hodnota. Nejvýš 3 kola, pak `conflict` s důvodem |
| `KeyTaken { current }` | vytvoření na obsazeném klientském klíči (Google `409` na `insert`): žádné třícestné sloučení (vytvoření nemá základ), ale `locate` a porovnání obsahu podle kapitoly 5.3; shoda → jako `Applied`, neshoda → `failed` `remote_id_collision` |
| `Rejected { rejection }` | trvalá chyba s typovaným důvodem (`Rejection::RemoteIdCollision` → `remote_id_collision`, `Rejection::Other` s popisem); jediné umístění → mutace se vrátí (entita se v `main.db` vrátí na revizi před mutací kompenzační projekcí se záznamem v žurnálu), stav `failed` |
| `Uncertain` nebo `sent` po restartu | `locate`, ne nové odeslání (kapitola 5.3). Po odeslání požadavku je `Uncertain` i timeout, přerušené spojení a každé `5xx`, protože zápis mohl projít |
| `Located::NotVisibleYet` | výpis poskytovatele zápis ještě neukazuje (People, až 10 min; zpoždění zná adaptér): engine volá `locate` znovu s back-offem a mezitím nic neposílá |
| `SyncError::RateLimited` | opakování přes omezovač účtu; `Sent` se nezapisuje znovu |
| `SyncError::Transient` | jen selhání **před odesláním** (spojení, DNS, TLS): opakování s back-offem; `Sent` se nezapisuje znovu |
| `SyncError::Unauthorized` | obnova tokenu a jedno opakování jako u čtení; druhé `Unauthorized` hned po obnově = `ReauthRequired` |
| `SyncError::ReauthRequired` | doručení `failed` s `reauth_required`, účet vyžaduje přihlášení; nové přihlášení doručení obnoví |
| `SyncError::MissingScope` | účet bez zápisových scope (připojený před #47): doručení `failed` s `missing_scope`, účet hlásí `missing`, opětovný souhlas doručení obnoví |
| `SyncError::Rediscover` | cílová kolekce zmizela (i `404` z `tasks.list` při `locate`): discovery účtu; zůstane-li kolekce pryč, doručení `failed` s `collection_gone`; je-li v ní dál uvedena, zkouší se znovu s rostoucí prodlevou |
| `SyncError::Permanent` a ostatní | doručení `failed` jako `Rejected` s `Rejection::Other` |
| chyba z `locate` (jakákoli) | odpověď neznámá, nic nezapsáno; zápis mohl projít, proto doručení **nikdy** neselže ani se nevrátí: zůstává `sent` (nebo `uncertain`, kde rozhoduje aplikace). `Permanent`, který nepomine, doručení předá aplikaci jako `uncertain` s důvodem `locate_failed` a textem chyby, aby nečekalo neviditelně. Po back-offu, obnově tokenu, novém přihlášení nebo souhlasu engine pokračuje `locate`, nikdy `apply`. Totéž platí pro čtení výjimek série po zápisu, o kterém `locate` nebo `apply` ví, že prošel (`hand_over`), kromě `Permanent`: zápis prošel, doručení je `synced`, chyba se zapíše do logu (`warn`) a výskyty zůstanou v sérii jako u výjimky, kterou poskytovatel nemá; výjimky přinese další čtení |

Upřesnění K7 (`musubi-engine/src/deliver.rs`):

- Základ rozdílu i třícestného sloučení je poslední surový stav položky dekódovaný kodekem poskytovatele (`ingest::provider_state`), ne dokument uložený pod `delivered_hash`: `items.observed` ve fázi 1–3 nese kanonický stav entity a průmět se pod hashem neukládá. Je to tentýž stav, který poskytovatel naposledy potvrdil nebo poslal.
- Příchozí stránka, která potká promítnuté a nedoručené mutace (i `failed` čekající na obnovu; `TenantStore::outstanding` je zahrnuje), se sloučí stejně (`project::rebase_page`): entita dostane sloučený stav, poražené hodnoty jdou do `conflicts`, a mutace, která příchozí změnou ztratí všechno, co ještě měla doručit (smazání, nebo všechna její pole), má doručení `conflict`, nikdy `synced`. Doručení tak nikdy nepošle verzi poskytovatele přes naši. Provizorní položka (náš create bez potvrzení) základ nemá: co přijde na její klíč, je ozvěna našeho vytvoření, a naše entita nad ní zůstává celá.
- Který stav poskytovatele je aktuální, rozhoduje jedno pravidlo (`asof.rs`), v transakci, která odpověď zapisuje. Čtení a doručování běží souběžně, výpis může za zápisem zaostávat (Google People uvádí minuty) a validátory nemají pořadí. Stav z přímé odpovědi (na zápis, nebo na čtení jedné položky) proto nese verze, které nahradil, a zda ho poskytovatel od té doby ukázal (`Versions`, sloupce v `items`, přežijí restart). Výpis ho nikdy nepřebije: tatáž verze ho potvrdí; nahrazená verze je před potvrzením zastaralá a nic nemění; cokoli jiného je cizí změna, položka se přečte přímo a platí ta odpověď. Nic se neignoruje navždy: nepotvrzený zápis se přečte přímo do 10 minut, zastaralá odpověď naplánuje přímé čtení s rostoucím odstupem a po čtyřech čteních po sobě, která ukážou nahrazenou verzi, platí ta. Výpis, který začal hodinu po přímé odpovědi, se u potvrzené položky bere tak, jak je, bez čtení navíc; jen ukáže-li některou z nahrazených verzí, přečte se položka přímo, ať je výpis jakkoli pozdní. Nahrazených verzí se drží nejvýš 32; jakmile se nejstarší zahodí, čte se přímo každá změna té položky z výpisu, protože zahozenou verzi už nelze poznat. Výpis navazující na přerušený (po restartu nebo chybě mezi stránkami) může být stejně starý jako ten první, a proto se za pozdní nepovažuje. Platí pro všechny poskytovatele, rozhoduje engine, ne adaptér.
- Zápis odmítnutý nad verzí, kterou poskytovatel dál ukazuje (čtení zaostává za odmítnutím), není kolo slučování: doručení čeká s odkladem umístění, nejvýš osm odmítnutí po sobě, pak `conflict`.
- Náš vlastní zápis na cestě, který stránka ukáže dřív než odpověď na něj, není cizí změna: pole, které naše mutace nastavily a které má odeslanou hodnotu, patří do základu (`project::echoed`). Pole, které zápis jen nesl s sebou, naší změnou není. Smazání, jehož odpověď se ztratila a které dřív uvidí synchronizace, je `synced`. Cizí změna není ani samotný posun `updated`, a proti našemu smazání ani `sequence`, kterou kodek nezapisuje (Google si ji počítá sám).
- Stejný klíč s mapou, kterou obě strany založily (první výjimka, účastník, upozornění), se slučuje po členech; seznam, který změnily obě strany (e-maily kontaktu), po prvcích. Sloučení seznamu ztrátu nezapisuje: prvek, který jsme odebrali a poskytovatel upravil, zůstane v upravené podobě (pro seznam je to jiný prvek) bez řádku v `conflicts`.
- Data, která `CodecWrite::project` nevidí (poskytovatel je neunese: `pref` u People, pořadí složek jména), jsou pomíjivá. Člen, kde se naše entita od základu liší jen v nich (průměty základu a entity se shodují), není naše změna (`project::uncarried`): když ho poskytovatel změnil, vyhraje jeho hodnota bez řádku v `conflicts`, stejně jako na obyčejné příchozí stránce bez čekajících mutací, která entitu přepíše dekódovaným stavem. shortcut: rozhoduje kodek stránky sám; s více umístěními (fáze 4) platí sjednocení toho, co unesou.
- `updated` patří enginu: rozdíl ho nebere v úvahu a vytvoření ho nese z hodin enginu (K4 z něj dělá `DTSTAMP`).
- Obnova `failed`: pracovník bere spolu s čekajícími i doručení `failed` s důvodem `reauth_required` nebo `missing_scope` (`TenantStore::revivable`) a pošle je znovu, jakmile je účet `Active` a kolekce bez chyby `missing_scope`; dokončená discovery pracovníka probudí.
- `Sent` nese i odeslaný zápis (`SentBody::write`, v `outbox.db` sloupec `deliveries.sent`, `OUTBOX_V2`): `locate` po restartu se ptá na ten zápis a od trvalého `sent_at`, ne na zápis sestavený z entity, jak je teď. Doručení, které mohlo dorazit (`sent`), pracovník vyřeší `locate` dřív, než entitu znovu porovná: nalezené se usadí `synced` a zbytek (vrácení změny, smazání po našem vytvoření) odejde jako nový zápis.
- Chyba přihlášení nebo souhlasu (`Unauthorized` po obnově tokenu, `ReauthRequired`, `MissingScope`) po zaznamenaném `Sent`, z `apply` i z `locate`, doručení nikdy neshodí: účet se označí a doručení čeká jako `sent`, po přihlášení pokračuje `locate`. `Failed` s důvodem `reauth_required`/`missing_scope` vzniká jen bez `Sent` (chyba přihlašovacích údajů před zápisem, nebo účet už přihlášení vyžaduje, když je mutace přijata). `Permanent` z `apply` je odmítnutí jako `Rejected` (vyrovnávací průmět).
- Přechodná chyba (`Transient`, chyba vlastního úložiště) odkládá jen své umístění: první opakování je hned další průchod, pak 30 s, 60 s a dál dvojnásobek, nejvýš 15 minut (`deliver/retry.rs`, v paměti, na hodinách enginu; po restartu se zkouší hned). `Retry-After` účtu má přednost před odkladem umístění. Výpadek účtu je v logu dvakrát, `warn!` na začátku a na konci, ne u každého pokusu. Pokus, který se má jen zeptat později, výpadek neukončí; doručení, selhání nadobro a `uncertain` ano. `NotVisibleYet` se ptá znovu v obnovovacím průchodu (15 s).
- Vytvoření, které se po ztracené odpovědi hledá podle obsahu (Google Tasks), se neodešle, dokud proces jednou nedočetl výpis jeho seznamu (`deliver/unlisted.rs`): bez něj by hledání nemělo odkud začít a smazání v aplikaci by nevidělo. Nic se nezapíše jako `Sent`; doručení si výpis samo vyžádá (start procesu sám běžný výpis seznamů bez push kanálu neurychlí) a odejde hned po jeho konci, i když mu zbývá odklad. V běžném případě je to po startu jedno zdržení o jednu deltu seznamu. Když výpis selže nebo trvá déle než obnovovací průchod (15 s), platí odklad a hlášení výpadku účtu jako u přechodné chyby. `GET /v1/mutations/{id}` po celou dobu uvádí důvod `collection_not_listed` a text chyby.
- Ozvěna vlastního vytvoření pod klíčem, který dal poskytovatel (Google Tasks, People), se s naší entitou spojí, až žádná její mutace není na cestě: úpravy ozvěny odejdou a skončí jako úpravy toho objektu, pak naše entita převezme klíč a aktuální stav objektu přijde jako příchozí změna nad tím, co jsme poslali (`deliver/echo.rs`). Odpověď na vytvoření zatím drží nový trvalý `Sent` s klíčem poskytovatele, takže se po restartu nehledá podle obsahu a neposílá podruhé. Dokud se odpověď ztratila a `locate` vytvoření ještě nenašel, úpravy a smazání položky, jejíž stav u poskytovatele je přesně to, co takové vytvoření poslalo, čekají (`Engine::may_be_unlocated`): jinak by objekt hledání podle obsahu schovaly a vytvoření by odešlo podruhé. Vytvoření `uncertain` už nic nedrží, rozhoduje aplikace. Úkol změněný nebo smazaný přímo v aplikaci Google Tasks takto podržet nejde; pro něj platí pravidlo kandidátů v kapitole 5.3 (`deliver/candidates.rs`).
- Návrat na binárku bez `deliver/echo.rs` není bezpečný, dokud potvrzené vytvoření čeká na ozvěnu (doručení `sent` s klíčem poskytovatele): starší binárka ten klíč bere za klientský, `locate` nic nenajde a vytvoření odejde podruhé. Před návratem nechte taková doručení doběhnout do `synced`.
- Odklad přechodné chyby končí dřív, jakmile účtu projde čtení nebo doručení: uvolní se dvě čekající umístění a každé jejich úspěšné doručení uvolní další dvě, takže obnovený poskytovatel nedostane všechno najednou. Uspíšené umístění se uspíší znovu, až když doběhne jeho vlastní odklad a účtu potom selže čtení; zápis, který poskytovatel pokaždé odmítne, tak drží svůj rostoucí odklad, i když čtení občas selhávají. `Retry-After` má přednost i tady.

Ochrana proti smyčce u jednoho umístění: ozvěna vlastního zápisu se pozná podle validátoru; když poskytovatel validátor v deltě změní bez změny obsahu (iCloud po `PUT`), `lift` dá prázdnou záplatu a nic se nedoručuje.

### 5.3 Nejistý výsledek po druzích a poskytovatelích

| Poskytovatel a druh | Vytvoření | Úprava, smazání |
| --- | --- | --- |
| Google Calendar | `locate` = `events.get` podle id odvozeného z umístění; existuje-li, **porovnat obsah** s odeslaným (O4: kolize nemusí být odhalena); shoda → `Applied`, neshoda → `failed` `remote_id_collision`, nic → znovu poslat (id je stejné, takže druhé vytvoření je bezpečné) | `get`; validátor a průmět rozhodnou mezi „prošlo" a „neprošlo"; neprošlo → nové podmíněné odeslání |
| Google Tasks | klientské id server ignoruje (T10). `locate` = `tasks.list` s `updatedMin` = `sent_at` − 1 min v cílovém seznamu a shoda obsahu (název, poznámky, termín, stav). Právě jedna shoda → `Applied`; dvě a víc → `uncertain` s nimi. Žádná shoda → engine přečte běžnou deltou (`Provider::changes`) vše, co se v seznamu změnilo nebo smazalo od kurzoru uloženého se `Sent`: to je konec posledního dočteného výpisu, nikdy místo uprostřed přerušené delty, která by novější změny vynechala. Vlastní kurzor kolekce tím neposune. Vytvoření, před kterým proces od startu seznam ještě nedočetl, se neodešle a čeká na první dočtený výpis (5.2, `deliver/unlisted.rs`). Bez použitelného kurzoru (vypršel, nebo `Sent` zapsala starší verze bez něj) přečte celý seznam a vezme změněné od `sent_at` − 1 min (smazané pak nevidí). Vyřadí úkoly, které prokazatelně nejsou z tohoto vytvoření: úložiště je mělo před odesláním; poskytovatel je naposledy změnil dřív než 1 min před odesláním; vytvořilo je jiné naše vytvoření; nebo mají přesně obsah jiného našeho vytvoření se ztracenou odpovědí. Zbývá-li nějaký → `uncertain` se všemi zbylými (smazané navíc v `deleted_candidates`), **neposílá se znovu** (rozhodnuto 22. 12. 2026); nezbývá žádný → znovu poslat; deltu nejde přečíst → doručení čeká jako `sent`. Engine nikdy sám nevybere (rozhodnuto 29. 11. 2026). Dvě vytvoření si nikdy nevezmou týž úkol: nález se zapisuje po jednom na účet. Aplikace rozhodne přes `POST /v1/mutations/{id}/resolve` (`adopt` kandidáta, nebo `resend` s rizikem duplicity; K9) | jako Calendar; Tasks `If-Match` u `patch` i `delete` vynucuje (`412`, live-t13.md 4) |
| Google People | značka v `clientData` (klíč `musubi.placement`, hodnota id umístění; O8). `locate` = výpis spojení s polem `clientData` od `sent_at`, shoda značky. Zpoždění propsání zápisu do výpisu („několik minut", O8; T10 naměřila 0,1–0,2 s v deltě) → `locate` bez nálezu se opakuje do 10 min, teprve pak „nic" | etag v `updateContact`; `get` a porovnání |
| CalDAV, CardDAV (generic) | `locate` = `GET` deterministické URL; tělo porovnat s odeslaným (UID a průmět, ne bajty, protože server může tělo přepsat) | `GET`, porovnání validátoru a průmětu |
| iCloud | jako generic. **Hvězdičkové podmínky profil `icloud` u CalDAV neposílá** (CardDAV `If-None-Match: *` dodržuje s `403`, viz níže) (`If-None-Match: *` přepíše existující, `If-Match: *` vytvoří chybějící; live-k13.md 4.2). Ochranu proti přepsání dává jen nové jméno (id umístění); před opakovaným vytvořením po nejistotě vždy `GET` | `If-Match` s etagem funguje (`204`/`412`) u CalDAV; u CardDAV **(neověřeno)**, `403` z vdirsyncer #1145 (I1), T14 |

Profil zápisu je data v `musubi-dav::profile` (`WriteRules { caldav_create_star: bool, carddav_create_star: bool, carddav_delete_conditional: bool }`), ne větev kódu a ne kontrakt. `generic` má vše `true`, `icloud` `false`, `true`, `false`: iCloud CalDAV `If-None-Match: *` ignoruje (live-k13.md 4.2), iCloud CardDAV ho dodržuje odpovědí `403` (live-t14.md 3.2), takže vytvoření kontaktu hvězdičku posílá a na `403` udělá `GET`: kontakt existuje → `KeyTaken` s aktuálním, jinak `Rejected`. T14 (live-t14.md 3.2) dále naměřila, že iCloud CardDAV `If-Match` u `PUT` dodržuje (`carddav_if_match` by měl jen hodnotu `Verified`, proto ho profil nemá), ale u `DELETE` ho ignoruje (smaže i se zastaralým etagem, chybějící kontakt `204`). Kontakty iCloudu proto hlásí `conditional_delete: None` a smazání dělá `GET` + porovnání validátoru těsně před nepodmíněným `DELETE`, s rizikem R5 (změna mezi `GET` a `DELETE` se ztratí). Stejnou cestu jde úprava i smazání objektu bez ETagu (syntetický validátor `musubi:sha256:…`).

### 5.4 Druhy mutací

| Druh | Ve fázi 3 | Poznámka |
| --- | --- | --- |
| vytvoření entity v kolekci | ano | jedno umístění s rolí `primary` |
| úprava polí (záplata) | ano | události, úkoly, kontakty |
| úprava jednoho výskytu (přidání nebo změna výjimky), zrušení výskytu (EXDATE, u Googlu `status: cancelled` instance) | ano | klíčem je původní začátek výskytu |
| „tento a následující" (rozdělení série) | ne | rozhodnuto 29. 11. 2026: mimo fázi 3; API takový druh mutace nemá |
| smazání entity | ano | s jedním umístěním „zaniká umístění" = „smazat všude" |
| RSVP vlastního účastníka | ano | kapitola 5.5 |
| změny organizátora (čas, účastníci, zrušení schůzky) | ano | kapitola 5.5 |
| skupiny kontaktů, fotky, přesun mezi kolekcemi, založení a smazání kolekce | ne | kapitola 11.3 |

API odmítne **před přijetím** typovanou chybou mutaci, kterou jediné umístění neunese (`unsupported_field` se seznamem polí; u Tasks třeba čas termínu, opakování a připomenutí, kapitola 2.6 návrhu). Tichá ztráta pole není dovolená. Co umístění unese, ví jen kodek: engine v `prepare` nejdřív porovná entitu před záplatou a po ní (položky seznamů podle toho, čím jsou, `patch::align`, ne podle pořadí) a posuzuje jen to, co záplata opravdu mění; zopakovaná hodnota se neodmítá nikdy, ani uvnitř seznamu nahrazeného celého. Odebrané je jen to, co entita před záplatou měla a po ní nemá: co má poskytovatel navíc (organizátor, výchozí hodnoty, připomenutí), důvodem k odmítnutí není nikdy, a odebrání položky mapy, kterou poskytovatel nikdy nepřevzal, pro něj změnou není. Z výjimek série se čtou jen ty, které záplata mění, a k nim jedna nezměněná (`Codecs::excerpt`); všechny jen tehdy, když záplata mění pravidlo nebo čas série, ze kterých plynou jejich klíče a časy, nebo když je kodek neumí oddělit. Co by kodek odmítl jen kvůli nečteným, ukáže až doručení. Změny pak porovná s jeho `project` (hodnota, po které v průmětu nic nezbylo, je ztracená; jiný klíč, pořadí nebo zápis téže hodnoty ne) a nanečisto spustí `encode` nad posledním surovým stavem položky, tedy stejný zápis, jaký by šel k poskytovateli. Má-li entita víc umístění, stačí k odmítnutí jedno, které pole neunese (roli `copy`, jejíž přibližná pole se jen vrátí, přidá fáze 4). Druh bez zapisovače se neposuzuje, jeho doručení čekají. Když se pole ukáže jako neuložitelné až při doručení (položka se u poskytovatele mezitím změnila), skončí `failed` s důvodem `unsupported` jen doručení mutace, která ho mění: vrátí se celá, i se svými uložitelnými poli, a zpráva jmenuje všechna neuložitelná. Ostatní čekající mutace entity odejdou. Co která mutace mění, drží `mutations.edits` (kapitola 4.2); když to známo není, odejde úprava bez hodnot, které uložit nejde (mohla je jen opakovat, v logu je varování), a selže jen tehdy, když by nic jiného nepřinesla. `synced` bez pole neskončí.

### 5.5 RSVP a změny organizátora

Fáze 3 nemá místní účastníky (adresář plánovacích adres a schránka jádra jsou fáze 6). Každý účastník je proto vnější a jeho kanál je `provider` nebo `none` (kapitola 14.6 návrhu).

- **Google, organizátor:** změna času, účastníků nebo zrušení s `sendUpdates=all` (výchozí) nebo `externalOnly` podle mutace. `sendUpdates=none` engine u schůzky s účastníky **nepoužije** (O5: varování o ztrátě událostí). Zápis `attendees[].responseStatus` za jiného účastníka ve fázi 3 nenabízí (O6 a T9 krok 4; patří k místním účastníkům ve fázi 6).
- **Google, pozvaný:** RSVP = `PATCH` vlastního `attendees[self].responseStatus` s podmínkou `If-Match`.
- **CalDAV, organizátor:** zápis do vlastní kopie; rozeslání dělá server s plánováním (RFC 6638). Kolekce bez plánování s vnějšími účastníky → `no_scheduling_channel` před přijetím. Dnešní `musubi-dav::discover` kolekce `schedule-inbox`/`schedule-outbox` jen přeskakuje a podporu RFC 6638 neukládá; K6 ji zjistí (hlavička `DAV: calendar-auto-schedule`, `schedule-outbox-URL` principála) a uloží po kolekci **(neověřeno, který signál servery spolehlivě dávají)**. `SCHEDULE-AGENT=CLIENT` se ve fázi 3 nezapisuje (místní účastníci nejsou; iCloud ho navíc ignoruje, I2).
- **CalDAV, pozvaný:** RSVP = změna `PARTSTAT` vlastního `ATTENDEE` v kopii přes vrstvu záplat; server pošle REPLY **(neověřeno pro iCloud, T14)**.
- Schopnosti plánování už v kontraktu v0 jsou: `ProviderDescriptor::scheduling` typu `SchedulingCapabilities { mode, invite_suppression, organizer_writes_reply }` (`capability.rs`, kapitola 6.2 návrhu). Fáze 3 je jen vyplní daty v adaptérech. Příznak plánování po kolekcích (CalDAV) přibude aditivně jako pole se serde default u `RemoteCollection` (kapitola 6).

„Uloženo" a „pozvánky doručeny" jsou různá tvrzení; engine tvrdí jen první (kapitola 3.5 návrhu).

## 6. Kontrakt adaptéru: v0 → v0.1 (aditivní)

**Změna je aditivní, ne lámající.** Podle pravidel v0 (`docs/contract/v0.md` kapitola 4) je nový trait, nová výchozí metoda traitu a nové pole se serde default u struktury s `#[non_exhaustive]` změna v0.x. Zápisy proto kontrakt zvednou na **v0.1**, ne na v1. Soubor `docs/contract/v1.md` vznikne jen tehdy, když T13, T14 nebo K11 vynutí změnu signatury nebo významu existující položky; pak platí pravidlo v1 (všechny adaptéry v tomtéž PR, celá konformační sada zelená). **Rozhodnuto 29. 11. 2026:** zápisový kontrakt se jmenuje **v0.1**. Je aditivní, test zmrazení dostane `write.rs` a test `contract_additive` zůstává trvale.

Co přibude:

| Položka | Modul | Druh změny |
| --- | --- | --- |
| `Provider::writer(&self) -> Option<&dyn ProviderWrite> { None }` | `provider.rs` | nová výchozí metoda (stejný vzor jako `push()` a `oauth()`, plán fáze 2, 3.9) |
| `trait ProviderWrite: Provider { async fn apply(&self, cx, req: &WriteRequest) -> Result<ApplyOutcome, SyncError>; async fn locate(&self, cx, req: &WriteRequest) -> Result<Located, SyncError>; }` | `write.rs` (nový) | nový trait |
| `Located { Found { object }, Absent, Ambiguous { candidates }, NotVisibleYet }` | `write.rs` | nový výčet, `#[non_exhaustive]`, varianty s daty také, s konstruktory `found`, `ambiguous`. `Option<RemoteObject>` by nejednoznačnou shodu Tasks (kapitola 5.3) neunesl; význam `Found`/`Absent` závisí na operaci (po smazání je `Absent` úspěch) |
| `WriteRequest { kind, op, sent_at, send_updates }` s `WriteOp { Create { collection, client_key, body }, Update { target, base: WriteBase { validator, raw }, body }, Delete { target, validator } }` a `SendUpdates { All, ExternalOnly }` | `write.rs` | nové typy, `#[non_exhaustive]` (i varianty `WriteOp`) s konstruktory. Tělo je `Raw`; úprava nese surový základ vždy (typ ho vynucuje). Jméno ne `Delivery`, protože `placement::Delivery` už existuje |
| `ApplyOutcome { Applied { object, validator, refetch }, Conflict { current }, KeyTaken { current }, Rejected { rejection: Rejection }, Uncertain }` a `Rejection { RemoteIdCollision, Other(String) }` | `write.rs` | nové výčty, `#[non_exhaustive]` (i varianty s daty, s konstruktory). Význam výsledků a chyb `SyncError` z `apply` a `locate` je v kapitole 5.2 a v dokumentaci `ProviderWrite` |
| `trait KindWrite: Kind { type Patch: … }` a záplaty `EventPatch`, `TaskPatch`, `ContactPatch` | `write.rs` | nový trait; `Kind` se nemění (přidaný asociovaný typ bez výchozí hodnoty by byl změnou existujícího traitu) |
| `trait CodecWrite<K: KindWrite>: Codec<K> { fn encode(…); fn project(…); fn lift(…); }` | `write.rs` | nový trait (plán fáze 2, 3.8: `Codec` se nerozšiřuje) |
| `RemoteCollection::scheduling: Option<SchedulingMode>` (CalDAV kolekce s plánováním na serveru) | `provider.rs` | nové pole se serde default u struktury s `#[non_exhaustive]` (stejný vzor jako `delta` a `push`) |
| `ProviderDescriptor::scheduling` (`mode`, `invite_suppression`, `organizer_writes_reply`) | data v adaptérech | beze změny kontraktu; struktura je ve v0 |
| `KindCapabilities::write = true` u zapisovatelných druhů, `conditional_update`/`conditional_delete`/`client_id` podle T13 a T14 | data v adaptérech | beze změny kontraktu |

Test zmrazení:

- `crates/musubi-testkit/tests/contract_freeze.rs`: do `MODULES` přibude `crates/musubi-model/src/write.rs`; `docs/contract/v0.md` dostane v kapitole 5 nový hash `provider.rs` a řádek `write.rs` (`capability.rs` jen tehdy, když se jeho kód změní; hash je SHA-256 normalizovaného textu bez komentářů a prázdných řádků do `#[cfg(test)]`, takže samotná dokumentace se nepočítá), v kapitole 6 záznam „v0.1 (fáze 3): zápisy, důvod, seznam položek", v kapitole 2 odstavec „kontrakt slovy" pro zápis a v kapitole 3 ověření zápisů (K10, K11).
- Nový test `crates/musubi-testkit/tests/contract_additive.rs`: drží doslovnou kopii minimálního `impl Provider` a `impl Codec<Event>` (`musubi_model::kind::Event`) tak, jak se psala proti v0 (bez `writer`, bez `CodecWrite`), a musí se přeložit. Tím je aditivita dokázaná překladačem, ne jen tvrzená.
- Modulová dokumentace `provider.rs` (řádky 4–8: „without changing anything here") po přidání `writer` neplatí. K1 ji přepíše na popis v0.1.
- Teoretické riziko výchozí metody: adaptér, který implementuje i jiný trait s metodou `writer`, by při volání `x.writer()` dostal chybu E0034 (nejednoznačná metoda). Dnes žádný takový trait v adaptérech není; `contract_additive` to při překladu odhalí.
- Pořadí v PR: K1 změní kontrakt i `v0.md` v tomtéž PR (jinak `contract_freeze` selže). Změny kontraktu z K5–K8 jdou každá s úpravou `v0.md`; K12 ověří, že záznam v kapitole 6 je úplný.

## 7. Vrstva záplat (`musubi-ical::patch`)

Podle calcard.md (doporučení 1, verdikt „adopt s vlastní patch vrstvou"), odhad 400–800 řádků **(neověřeno)**:

- raw splice nad posledním surovým stavem; value-only splice **odmítne** každý řádek s `ENCODING` nebo `CHARSET` (i holé parametry vCard 2.1) a takový řádek přepíše celý, nebo záplatu odmítne;
- po každém splice vrstva **sama** znovu parsuje výsledek a porovná AST s očekávaným (liší se jen cílová vlastnost); nesoulad = `Unsupported`, nikdy tichý zápis;
- přidání a odebrání komponent (výjimky `RECURRENCE-ID`, EXDATE) je nejrizikovější část (calcard.md) a má vlastní fixtures;
- žádné `to_string()` celého `ICalendar`/`VCard` (test `no_reserialize.rs` platí dál) a žádná cesta JSCalendar/JSContact → iCalendar/vCard;
- vytvoření bez základu: šablona, kterou vrstva skládá po řádcích (VERSION, PRODID, UID = id umístění, DTSTAMP), ne serializace calcardu;
- Google JSON (`musubi-google`) záplatu nepotřebuje: `events.patch`, `tasks.patch` a `updateContact` s `updatePersonFields` posílají jen změněná pole.

## 8. Konformační sada pro zápis

Scénáře přibudou jako JSON do `crates/musubi-testkit/conformance/` (vedle dnešních `initial_read.json` a dalších) a běží proti falešnému Googlu, falešnému DAV (režimy `generic` a `icloud`) a Radicale. `trait Target` dostane `inject` pro nové chyby a `remote(handle)` pro čtení stavu u poskytovatele bez Musubi.

| Scénář | Co ověří | Google | DAV | Radicale |
| --- | --- | --- | --- | --- |
| `write_create_*` (událost, úkol, kontakt) | vytvoření, ozvěna no-op, `synced` | ✔ | ✔ | ✔ |
| `write_update_series`, `write_update_occurrence`, `write_cancel_occurrence` | série a výjimky | ✔ (jen události) | ✔ | ✔ |
| `write_delete` | smazání, náhrobek, ozvěna | ✔ | ✔ | ✔ |
| `write_conflict_disjoint` | cizí změna jiného pole → sloučení, zopakování | ✔ | ✔ | ✔ |
| `write_conflict_same_field` | příchozí vyhrává, záznam v `conflicts`; mutace, které nic nezbylo, končí `conflict` | ✔ | ✔ | ✔ |
| `write_uncertain_create` | „timeout po commitu" → `locate` → `synced`, jeden objekt; zvlášť pro události, úkoly a kontakty (Google: Calendar, Tasks s jedinou shodou, People; DAV: VEVENT, VTODO, vCard) | ✔ | ✔ | — (chybu nejde vyvolat) |
| `write_uncertain_update` | totéž pro úpravu | ✔ | ✔ | — |
| `write_uncertain_tasks_ambiguous` | dvě shodné kopie, obě vzniklé po odeslání (naše a uživatelova) → `uncertain` s oběma jako kandidáty, nic se neposílá | ✔ (Tasks) | — | — |
| `write_uncertain_tasks_known_twin` | shodný úkol, který dočtený výpis uložil už před odesláním, prokazatelně není náš → `synced` se zbylým úkolem, jedno odeslání; další úprava jde jen do něj | ✔ (Tasks) | — | — |
| neznámý úkol po ztracené odpovědi (`musubi-engine/tests/cases/unknown.rs`, `musubi-syncd/tests/write.rs`) | náš úkol změněný nebo smazaný v aplikaci Google Tasks, nebo cizí nový úkol → `uncertain` s kandidátem; `adopt` i `resend` bez ztráty a bez duplicity; bez neznámého úkolu jedno nové odeslání; restart mezitím; vytvoření po startu čeká na první dočtený výpis, i když výpis opakovaně selhává; delta přerušená před odesláním; několik ztracených vytvoření v seznamu; smazaný seznam → `failed` s `collection_gone`, i u mazání (odeslaného i čekajícího): nelze poznat, zda zanikl, nebo jsme ztratili přístup; kandidát ze zpožděného výpisu se před uložením přečte přímo | ✔ (Tasks) | — | — |
| `write_collision` | Google id existuje s jiným obsahem → `failed remote_id_collision` | ✔ | — | — |
| `write_icloud_stars` | profil `icloud` nepošle `If-None-Match: *` ani `If-Match: *` | — | ✔ (`icloud`) | — |
| `write_rejected` | `400`/`403` → `failed`, mutace vrácena kompenzační projekcí | ✔ | ✔ | ✔ |
| `write_coalesce` | 20 mutací téže entity během pomalého zápisu → nejvýš 2 zápisy | ✔ | ✔ | ✔ |
| `write_idempotency` | stejný klíč 2× → jedna mutace; jiný hash → `422` | ✔ | ✔ | ✔ |
| `rsvp_*`, `organizer_*` | kapitola 5.5 | ✔ | ✔ | ✔ (bez rozesílání) |
| `write_missing_scope` | účet bez zápisových scope → `failed missing_scope` | ✔ | — | — |

Falešné servery dostanou chyby: `TimeoutAfterCommit` (zápis provede, spojení zavře bez odpovědi), `StaleValidator` (vynutí `412`), `Rewrite` (iCloud: změní tělo a etag po `PUT`), `PreconditionFailed400` (People), `IgnoreClientId` (Tasks), `Latency(ms, jitter)` pro Z2, i zvlášť pro koncový bod Googlu (`FakeGoogle::set_endpoint_latency`) nebo druh požadavku DAV (`FakeDav::set_latency_for`). Oba falešné servery zaznamenají, jak dlouho u nich každý požadavek byl (`served()` počká, až u nich žádný neběží, a vydá záznam od minulého volání), a Z2 to odečte. Každá chyba má test tvaru odpovědi jako dnešní `google_server.rs` a `dav_server.rs`.

## 9. Test výpadku napájení

`kill -9` ani `abort()` nezahodí page cache (storage.md, „Co test neověřuje"). Fáze 3 proto přidá skutečný test ztráty nesynchronizovaných dat. Oba nástroje potřebují root nebo VM; lokálně u vlastníka `sudo` vyžaduje heslo.

| Varianta | Kde a kdy | Co dělá |
| --- | --- | --- |
| **LazyFS** (FUSE, připnutý commit, build ze zdrojů) | job `powerloss` v nightly a `workflow_dispatch` na `ubuntu-24.04` (hostované runnery mají `sudo` bez hesla); zda runner dovolí FUSE mount, je **(neověřeno)** a K2 to ověří jako první krok | `musubi-testkit` binárka `powerloss` pustí zátěž přijetí (16 tenantů, `Accept` + `Sent` + `Outcome`, s rotací) na mountu LazyFS, v náhodném bodě pošle `lazyfs::clear-cache` (zahodí vše bez `fsync`) a zabije proces; restart, ověření; 200 kol v nightly |
| **`dm-log-writes`** + `replay-log` (jako xfstests generic/482) | skript `scripts/powerloss/dm-log-writes.sh` ve VM (`virtme-ng` nebo libvirt), spouští **koordinátor ručně**: při přijetí K2, po každé změně `acceptlog` a před K11; na ext4, XFS a btrfs s `nodatacow` (FS spiku a disku vlastníka, R13) | zaznamená všechny zápisy na loop zařízení, přehraje stav ke každé značce flush/FUA, připojí a ověří; pokryje každý bod, kde mohl proud vypadnout |

Ověření po každém kole (stejné pro obě varianty):

- každé potvrzené přijetí (klient si zapsal pozici po odpovědi) je v logu nebo v `outbox.db` a promítne se; žádné zdvojené (klíč idempotence nejvýš jednou);
- start buď projde, nebo selže jen v případech „zastavení" z tabulky v kapitole 3.2. Ty se při výpadku napájení **nesmí** objevit, protože patří jen k poškození médiem; jejich výskyt je chyba;
- pro každý stav: který řádek tabulky z kapitoly 3.2 nastal (počet podle řádků do zprávy). Zvlášť se ověří: poslední potvrzená dávka bez `C` zůstane, utržené `C(N)` na začátku posledního zápisu dávku N neodstraní a potvrzená dávka se nikdy neodřízne. Kdyby se některý z těchto bodů nepotvrdil, platí náhradní návrh se dvěma `fdatasync` z kapitoly 3.2 a rozhodne vlastník;
- **varianta „kill, restart, opakování, výpadek" (H1):** `kill -9` po `write` a před `fdatasync`, restart, klient zopakuje požadavky se stejnými klíči a dostane potvrzení, potom `clear-cache` (LazyFS) nebo stav bez posledního flushe (`dm-log-writes`). Každé takto potvrzené přijetí musí přežít;
- obnova ze zálohy po výpadku (kapitola 3.5): po úspěšném `restore` se značka `meta.restored_at_pos` najít musí, a když `restore` nedoběhl, nesmí zbýt částečně zapsaná značka;
- `Sent` bez `Outcome` a bez značky v `main.db` vede po restartu na `uncertain`, nikdy na nové odeslání (proti falešnému Googlu počítadlo vytvoření); se značkou zůstane `synced` a poskytovatel nedostane žádný dotaz na objekt;
- `Outcome`, na který se nečekalo, po výpadku je, nebo není; je-li po něm potvrzený jiný příkaz, je vždy;
- `main.db` se `synchronous=FULL`: co klient viděl (id entity, pořadové číslo žurnálu, entita potvrzeného zápisu), výpadek napájení nevezme zpět; `outbox.db` se `synchronous=NORMAL`: ztracené transakce dorovná replay; `meta.projected` nikdy není nad `meta.applied` po replayi.

Výsledek se zapíše do `docs/research/phase3/powerloss.md` s výslovným rozsahem: který nástroj, která FS, kolik stavů. **Rozhodnuto 29. 11. 2026:** když LazyFS na hostovaném runneru nepoběží, stačí ruční běh `dm-log-writes` ve VM s výsledkem zapsaným v `powerloss.md`. Nightly job se pak vypne a kritérium K2 stojí na ručním běhu. Vlastní runner s rootem je odložený (kapitola 11.2).

## 10. Kontrolní body

Fáze začíná accept logem (rozhodnutí vlastníka). K0 a K1 běží souběžně: formát logu nese tělo příkazu jako neprůhledné bajty a na kontraktu adaptéru nezávisí, a `OUTBOX_V1` (aplikace `Accept`, okno deduplikace, značka obnovy) patří do K0, ne do K1. T9, T13 a T14 spouští koordinátor, ne pracovník ani CI, a mohou běžet hned.

```
K0 accept log ─┬─ K2 výpadek napájení ─────────────────────────────────────────────┐
               └──────────────┐                                                    │
K1 rozhraní v0.1 ─┬───────────┴─ K3 outbox, promítnutí, překryv ─┬─ K7 engine ─┐   │
                  ├─ K4 vrstva záplat ─────────────┐             │             │   │
                  │                                ├─ K6 DAV ────┼─────────────┼─ K8 RSVP/organizátor ─┐
                  ├─ K5 Google ────────────────────┼─────────────┘             │                       │
                  │                                │                           └─ K9 server ───────────┼─ K10 důkaz ─ K11 živá kontrola ─ K12 kontrakt v0.1
T13 živě Google zápisy ─────── (→ K5)              │                                                   │
T14 živě iCloud zápisy ───────────────────────── (→ K6)                                                │
T9 živě pozvánky Google ──────────────────────────────────────────────── (→ K8)                        │
                                                                         K2 ───────────────────────────┘
```

Závislosti, které diagram zjednodušuje: K7 testuje s `FakeProvider` (dostane `ProviderWrite`) a nečeká na K5 ani K6. K8 potřebuje K5, K6, K7 a T9. K9 potřebuje K3, K5, K6 a K7 (e2e i `restore_older_backup` doručují falešnému Googlu, Radicale a falešnému iCloudu). K10 čeká na K2, K8 a K9.

### K0. Sdílený accept log

- **Cíl:** kapitola 3 v produkčním kódu.
- **Crates:** `musubi-store-sqlite` (`acceptlog.rs`, `outbox.rs`: `OUTBOX_V1`, aplikace `Accept`, `durability_barrier`, `idem_lookup`, prořezávání, `mark_restored`; `schema.rs`: `OUTBOX_V1`, `CONTROL_V3`), `musubi-model` (`store.rs`: `AcceptLog`, `Pos`, `Cmd` jako neprůhledné bajty + tenant + druh), `musubi-syncd` (`admin.rs`: záloha a obnova se značkou).
- **Hotovo:**
  - formát z kapitoly 3.1: záznam o potvrzení dávky N v zápisu dávky N+1, jeden `fdatasync` na dávku, nečinné vyprázdnění po `commit_idle` a zapečetění segmentu při rotaci;
  - obnova z kapitoly 3.2. Každý řádek tabulky má vlastní test. Fixtures jsou dvanáct případů poškození ze spiku (`corruption_cases` v `acceptgc.rs`; nulový úsek delší než dávka na konci už start nezastaví, ale odřízne se, protože za ním není platný pozdější zápis) a nové případy: poškozená zapečetěná dávka, neshoda CRC dávky v `C`, poškození s platným záznamem pozdějšího zápisu za ním, poslední dávka bez `C`, utržené `C` na začátku posledního zápisu, nezapečetěný ne-poslední segment, díra mezi segmenty a staré bloky smazaného segmentu za koncem dat;
  - `OUTBOX_V1` jako DDL s testem (soubor s vyšší verzí vrací `SchemaTooNew` a zůstane bajtově stejný) a aplikátor pro `Accept` (mutace, klíč idempotence, `meta.applied`); `Sent`, `Outcome` a doručení přidá K3. Tělo mutace je v K0 neprůhledné bajty, formát záplaty rozhodne K1;
  - rotace (prázdný segment se nerotuje) a mazání jen nejstaršího segmentu s bariérou trvanlivosti (kapitola 3.3);
  - okno deduplikace přes množinu nezapsaných klíčů, `idem_lookup` a `lost_in_restore`, se životním cyklem klíče z kapitoly 3.3;
  - vyprázdnění a nový segment po každé obnově (kapitola 3.2, bod 7), mez utrženého konce, `seg_id` a `log_id` v seedu CRC, zámek `accept_log_dir`;
  - náhrobek tenanta (kapitola 3.4) v `control.db` (nová migrace `CONTROL_V3` za `CONTROL` a `CONTROL_V2`: `tenants.deleted_at`, s testem jako ve fázi 2);
  - **značka obnovy (kapitola 3.5) je povinná část K0:** `backup_log_head` v záloze (`backup-complete.json`, čtená po zkopírování tenantů), výpočet `R` včetně případu „log pozadu" (`LogBehindBackup`, `--discard-log`), `meta.restored_at_pos` v `control.db`, `mark_restored` v outboxech (`restored_from`, `lost_in_restore`) a založení logu od `R` + 1 v `datadir::restore`, pravidlo „záznamy ≤ `R` se nekontrolují ani nepřehrávají" v obnově logu;
  - chyba `write` (i krátký zápis) a `fdatasync` → uzel přestane přijímat (test s vloženou chybou přes `#[cfg(feature = "crash-points")]`).
- **Přijetí:**
  - `accept_crash`: `kill -9` a body pádu (před zápisem dávky, po `write` a před `fdatasync`, po `fdatasync` a před odpovědí, po odpovědi před nečinným vyprázdněním, uprostřed rotace po zapečetění a před založením nového segmentu, před a po `unlink`, v obnově po `set_len` a před zapečetěním, po zapečetění a před `fsync` adresáře nového segmentu), 200 kol v PR, 1 000 v nightly; žádné ztracené ani zdvojené potvrzené přijetí;
  - `acceptlog_rotation`: požadavek s klíčem K přijatý v segmentu 1; rotace, bariéra, smazání segmentu 1; opakovaný požadavek s K dostane původní pozici a do logu se nic nezapíše; po 24 h (pevné hodiny) je K nová mutace;
  - `acceptlog_corruption`: tabulka případů z kapitoly 3.2. Každý buď odřízne (jen nepotvrzená data), nebo zastaví start s typovanou chybou;
  - `acceptlog_one_sync_per_batch`: pod souvislou zátěží (16 tenantů) je počet `fdatasync` roven počtu dávek plus nečinná vyprázdnění a zapečetění (počítadlo za `#[cfg(feature = "crash-points")]`); potvrzení dávky nikdy nečeká na záznam o potvrzení;
  - `acceptlog_flush_after_recovery`: bod pádu po `write` a před `fdatasync`, restart; počítadlo za `crash-points` ověří, že `fdatasync` ponechaného konce, zapečetění a nový segment proběhnou dřív než replay a první potvrzení, a že `w` v novém segmentu začíná od 0;
  - `acceptlog_outbox_ahead`: outbox s `meta.applied` nad hlavou logu zastaví start (`OutboxAheadOfLog`); `PositionInvariant` a hlava pod `meta.restored_at_pos` také;
  - `acceptlog_segments`: zaostávající tenant jen v nejstarším segmentu S1 zdrží mazání S2 (díra nevznikne); nečinný uzel po 1 h nerotuje prázdný segment; poslední segment s utrženou hlavičkou je prázdný; segment s cizím `log_id` zastaví start;
  - `acceptlog_tombstone`: záznamy tenanta s náhrobkem obnova přeskočí a podmínka mazání segmentu ho nepočítá; náhrobek zmizí až se segmentem;
  - `acceptlog_idem_handoff`: bod pádu a pozdržení aplikátoru mezi commitem `outbox.db` a odebráním klíče z množiny i opačně; opakovaný požadavek dostane vždy původní pozici. Klíč nevyřízené mutace (pevné hodiny, 25 h) je pořád obsazený; po vyřízení a prořezání je klíč nová mutace a druhý start nezastaví;
  - `acceptlog_restore` (kapitola 3.5, všechny varianty);
  - benchmark Z1 a Z4 v malém měřítku běží v `bench-smoke` (jen měří, viz kapitola 12.2).
- **Závisí na:** nic. Je to start fáze.
- **Souběžně:** K1, T9, T13, T14.

### K1. Rozhraní v0.1 a kostra

- **Cíl:** zafixovat rozhraní, aby K3–K7 běžely souběžně.
- **Crates:** `musubi-model` (`write.rs`, `provider.rs`: `writer` a `RemoteCollection::scheduling`, `capability.rs` beze změny, `store.rs`: operace z kapitoly 4.3, `placement.rs` beze změny), `musubi-store-sqlite` (podpisy s `todo!("K3")`), `musubi-testkit` (`FakeProvider` implementuje `ProviderWrite`; `contract_freeze`, `contract_additive`), `docs/contract/v0.md`.
- **Hotovo:** kapitola 6 celá včetně nové modulové dokumentace `provider.rs`; `MAIN_V4` jako DDL s migračním testem (`MAIN_V3` s daty → `MAIN_V4`, soubor s verzí 5 vrací `SchemaTooNew` a zůstane bajtově stejný; `OUTBOX_V1` je v K0); rozhodnutí formátu záplaty v `mutations.patch` (CBOR nebo kanonický JSON; doporučení: kanonický JSON, je čitelný v exportu a už ho máme jako typ `CanonicalJson` v `musubi-model::store`); typy chyb API (`stale_revision`, `unsupported_field`, `idempotency_key_reused`, `no_scheduling_channel`, `projection_lagging`, `accept_backpressure`, `lost_in_restore`).
- **Přijetí:** CI zelené včetně `contract_freeze` s novým hashem a `contract_additive`; `FakeProvider` bez `todo!()`; Google a DAV adaptéry se přeloží beze změny (vrací `writer() = None`).
- **Závisí na:** nic.
- **Souběžně:** K0.

### K2. Test výpadku napájení

- **Cíl:** kapitola 9.
- **Crates:** `musubi-testkit` (binárka `powerloss`), `scripts/powerloss/`, `.github/workflows/ci.yml` (job `powerloss`).
- **Hotovo:** první krok ověří, zda hostovaný runner připojí FUSE (výsledek do `powerloss.md`); LazyFS připnutý na commit s hashem tarballu; skript `dm-log-writes.sh` s návodem pro VM; ověření z kapitoly 9.
- **Přijetí:** 200 kol LazyFS bez nálezu v nightly, **nebo** (když FUSE na runneru nejde; rozhodnutí 7 z 29. 11. 2026) ruční běh `dm-log-writes` koordinátorem ve VM na ext4, XFS a btrfs s `nodatacow` s každým stavem flush ověřeným, včetně varianty „kill, restart, opakování, výpadek". Zpráva `docs/research/phase3/powerloss.md` uvádí počty stavů po řádcích tabulky z kapitoly 3.2 a výslovně potvrzuje, že se potvrzená dávka neodřízla a start se po běžném výpadku nezastavil. Jinak platí náhradní návrh z kapitoly 3.2. Zpočátku jen nad accept logem a aplikací `Accept` z K0; po K3 se rozšíří na `outbox.db` a `main.db` (včetně `accept_crash` rozšířeného o aplikátor a promítnutí, přesunuto z K3) a zopakuje před K11.
- **Závisí na:** K0 (rozšíření na K3).
- **Souběžně:** K1, K3–K9.

### K3. Outbox, promítnutí, replay a čtení vlastních zápisů

- **Cíl:** kapitola 4.
- **Crates:** `musubi-store-sqlite` (`outbox.rs`, `tenant.rs`: `project`, `unprojected`), `musubi-engine` (`project.rs`, `overlay.rs`, `merge.rs::apply_patch`).
- **Hotovo:** aplikátor rozšířený z K0 (jediný zapisovatel outboxu; přibudou příkazy `Sent`, `Outcome` a `insert_deliveries`); zámek přijetí tenanta a kontrola výchozí revize s překryvem; promítnutí krok 1 a 2; replay jako první při otevření tenanta (před stránkou příjmu); prozatímní položka; kompenzační projekce po `Rejected`; překryv se stropem; záloha `outbox.db` po `main.db` (test v `musubi-syncd/tests/backup.rs` už na pořadí čeká).
- **Přijetí:**
  - dvě souběžná přijetí téže entity se stejnou výchozí revizí: právě jedno projde, druhé `409 stale_revision`, i když první ještě není v `outbox.db`;
  - `read_your_writes`: aplikátor pozdržený bodem pádu; `GET /entities/{id}` hned po `202` vrátí změnu s `pending`; po uvolnění je výsledek bajtově stejný; `range?after=` počká na promítnutí, po 2 s `503 projection_lagging`;
  - replay: pád mezi krokem 1 a 2 promítnutí (bod pádu), pád po `apply_log` před `project`, pád po `project` před vyprázdněním překryvu; po restartu stejný stav `main.db` jako bez pádu;
  - doručení `sent` nebo s výsledkem dá umístění vždy; `pending` mimo nový výpočet se zruší před commitem vodoznaku (test s ručně připraveným outboxem, protože ve fázi 3 nový výpočet jinak nic neubírá);
  - `due_deliveries` nikdy nevrátí doručení mutace nad `meta.projected`;
  - každý nový bod pádu (`outbox-apply`, `insert-deliveries`, `project`, `project-committed`) má test s `kill -9` (`killed::acceptor_crash` a `killed::projection_crash` v `musubi-store-sqlite/tests/acceptlog.rs`). Rozšíření `accept_crash` o aplikátor a promítnutí (náhodné body nad celou cestou mutace) patří do K2.
- **Závisí na:** K0, K1.
- **Souběžně:** K4, K5, K6.

### K4. Vrstva záplat

- **Cíl:** kapitola 7.
- **Crates:** `musubi-ical` (`patch.rs`, `CodecWrite` pro `IcalCodec` a `VCardCodec`).
- **Přijetí:**
  - zlaté fixtures (`insta`): záplata každého sdíleného pole VEVENT, VTODO a vCard 3.0/4.0 nad fixtures z fáze 2 změní jen cílový řádek (bajtové porovnání zbytku);
  - přidání a odebrání výjimky, EXDATE, změna `PARTSTAT` vlastního `ATTENDEE`;
  - regresní test `single_line_qp_is_refused_not_corrupted` ze spiku a nové pro `CHARSET` a holé `QUOTED-PRINTABLE`;
  - property test: náhodná záplata nad náhodným fixture buď projde s AST, který se liší jen v cíli, nebo vrátí `Unsupported`; nikdy jiný AST;
  - těla přepsaná iCloudem (fixtures z K13b s delší `VTIMEZONE`) se dají záplatovat;
  - `no_reserialize.rs` dál zelený.
- **Závisí na:** K1.
- **Souběžně:** K3, K5.

### T13. Živá kontrola zápisů Googlu (spouští koordinátor)

- **Cíl:** potvrdit předpoklady K5. Na stávajícím testovacím účtu Google. **Zápisy jen do kalendáře, seznamu úkolů a kontaktů, které T13 sama založí**, a po kontrole je smaže.
- **Kroky:** Calendar: `insert` s id z base32hex, opakovaný `insert` se stejným id (očekává se `409`), `patch` s aktuálním a zastaralým `If-Match` (`412`), `delete` se zastaralým `If-Match` (dnes `Unproven`); Tasks: `patch` a `delete` s `If-Match` (vynucuje Tasks etag? **(neověřeno)**), tvar odpovědi na `patch`; People: `createContact` s `clientData`, `updateContact` se zastaralým etagem (`400 failedPrecondition` podle O8), čas do objevení nového kontaktu ve výpisu s `clientData` (opakovaně), `deleteContact`; účet bez zápisového scope: tvar `403` při zápisu.
- **Výstup:** `docs/research/phase3/live-t13.md`, fixtures bez osobních dat; hodnoty `conditional_update`, `conditional_delete` a `client_id` pro Tasks a People.
- **Závisí na:** nic; musí skončit před přijetím K5.

### T14. Živá kontrola zápisů iCloudu (spouští koordinátor)

- **Cíl:** předpoklady K6 pro profil `icloud`. Na Apple ID, které uživatel dal pro T11, K10 a K13b. **Zápisy jen do kalendáře `musubi-t14` a adresáře/kontaktů, které T14 sama založí**; existující data se nemění.
- **Kroky:** CardDAV `PUT` s `If-Match` aktuálním a zastaralým na kontakt, který T14 založí (vdirsyncer #1145, I1: `403`?); CardDAV `DELETE` s `If-Match`; CalDAV událost: vytvoření pod UUID jménem, úprava s `If-Match`, výjimka a EXDATE přes záplatu, zda iCloud tělo přepíše a jak (jako K13b u VTODO); vrací `PUT` tělo nebo jen ETag; RSVP jako pozvaný jen mezi dvěma adresami, které vlastní uživatel (druhý testovací účet, nebo T14 krok vynechá); `Retry-After` a `503` při zápisu, pokud nastanou.
- **Výstup:** `docs/research/phase3/live-t14.md`, anonymizované fixtures pro režim `icloud` falešného DAV; hodnoty profilu zápisu (`star_preconditions`, `carddav_if_match`).
- **Závisí na:** účet od uživatele (už je); musí skončit před přijetím K6.

### T9. Pozvánky a odpovědi v Googlu (spouští koordinátor)

- **Cíl:** T9 z providers.md (O5, O6) před K8.
- **Akce vlastníka před K8 (rozhodnuto 29. 11. 2026):** vlastník dodá druhý testovací účet Google a adresu mimo Google, kterou vlastní. Dokud je nedodá, T9 neběží a K8 se nepřijme.
- **Účty:** organizátor A = testovací účet Google; C = druhý testovací účet Google od vlastníka; „účastník mimo Google" = adresa vlastníka. Žádná jiná adresa se do žádné události nedostane. Události jen v kalendáři, který T9 sama založí.
- **Kroky:** 1–4 z providers.md (vytvoření se `sendUpdates=none` bez účastníků; `PATCH` přidá C se `sendUpdates=none`, e-mail a zobrazení u C při obou hodnotách „Add invitations to my calendar"; změna času se `sendUpdates=none`; A zapíše `attendees[C].responseStatus=accepted`, drží se?, totéž s účastníkem mimo Google). Navíc pro K8: RSVP C přes `PATCH` vlastního `responseStatus` s `If-Match`; zrušení schůzky organizátorem se `sendUpdates=all` (co dostane C).
- **Výstup:** `docs/research/phase3/live-t9.md`; zápis výsledku k O5 a O6 v providers.md a ke kapitole 14.6 návrhu.
- **Závisí na:** druhý účet od uživatele; musí skončit před přijetím K8.

### K5. Google: zápisy

- **Cíl:** `ProviderWrite` a `CodecWrite` pro Calendar, Tasks a People.
- **Crates:** `musubi-google`, `musubi-testkit` (zápis ve falešném Googlu a chyby z kapitoly 8).
- **Přijetí (proti falešnému Googlu, bez enginu):**
  - Calendar: `insert` s odvozeným id, `patch` s `If-Match`, `delete`; `412` → `Conflict`; `409` na `insert` po nejistotě → `locate` a porovnání obsahu; kolize s jiným obsahem → `Rejected remote_id_collision`;
  - Tasks: `insert` bez id, `patch`, `delete`; `locate` podle obsahu s `updatedMin`; dvě shodné kopie → `Located::Ambiguous` s oběma kandidáty (engine z toho udělá `uncertain` a sama nevybírá);
  - People: `createContact` s `clientData` značkou, `updateContact` s etagem a `updatePersonFields`, `400` s `error.status: FAILED_PRECONDITION` → `Conflict` (podle `error.status`, ne textu; `400 INVALID_ARGUMENT` → `Rejected`; live-t13.md 5), `deleteContact`; souběžnost 1 na účet;
  - Calendar po T13 (live-t13.md 9): smazaná událost zůstává jako `status: cancelled` a drží id, `insert` se stejným id po smazání dá `409`. `locate` bere `cancelled` jako `Absent`; nové vytvoření po smazání potřebuje nové odvozené id;
  - `403` zápisu bez scope → `MissingScope`; `429` → `RateLimited` bez zápisu `Sent` navíc;
  - mapování chyb zápisu podle kapitoly 5.2: po odeslání požadavku je `5xx`, timeout i přerušené spojení `Uncertain`, ne `Transient` (dnešní mapování čtení `5xx` → `Transient` se pro zápis nepřebírá);
  - capabilities po T13; `sendUpdates` podle kapitoly 5.5 (nikdy `none` s účastníky);
  - zlaté fixtures `encode` pro každý druh.
- **Závisí na:** K1, T13.
- **Souběžně:** K3, K4, K6.

### K6. DAV: zápisy

- **Cíl:** `ProviderWrite` pro CalDAV a CardDAV, profily `generic` a `icloud`.
- **Crates:** `musubi-dav` (`write.rs`, profil zápisu), `musubi-testkit` (zápis ve falešném DAV, režim `icloud` s prohozenými hvězdičkami a přepisem těla).
- **Přijetí (proti falešnému DAV a Radicale, bez enginu):**
  - `PUT` nového prostředku pod URL z id umístění (`generic` s `If-None-Match: *`, `icloud` bez hvězdičky), úprava s `If-Match`, `DELETE` s `If-Match`; `412` → `Conflict`;
  - odpověď bez těla → `Applied` s ETagem a příznakem „dočíst"; přepsané tělo (režim `icloud`) se uloží jako nový základ;
  - `locate` = `GET` URL; shoda podle UID a průmětu, ne bajtů;
  - CardDAV `If-Match` podle T14 (při `403` profil `carddav_if_match: Forbidden` → `conditional_update: None` a doručení dělá `GET` + porovnání validátoru těsně před `PUT`, s výslovným rizikem R5);
  - ochrana adres z fáze 2 platí i pro zápis (žádný `PUT` mimo povolené originy, test počítá požadavky);
  - po odeslání zápisu je každé `5xx` `Uncertain` (K1), i `503` s `Retry-After` a `507`; rozhodne `locate`, jehož `GET` má vlastní `RateLimited`/`Transient`. `401` → `ReauthRequired`, `429` → `RateLimited`.
- **Závisí na:** K1, K4, T14.
- **Souběžně:** K3, K5.

### K7. Engine: doručení, konflikty, nejistota

- **Cíl:** kapitola 5.1–5.4.
- **Crates:** `musubi-engine` (`deliver.rs`, `merge.rs`, registr: `writer()` a `CodecWrite` po druzích).
- **Přijetí (s `FakeProvider` a `musubi-store-sqlite` jako dev-závislostí, pevné hodiny):**
  - pracovník se probudí do 10 ms po commitu `project` (ne po 15 s);
  - souběžnost po umístěních, sériově na vzdálený zdroj; People 1 na účet;
  - sloučení čekajících změn (`write_coalesce` v malém);
  - třícestné sloučení: tabulka případů z kapitoly 12.6 návrhu pro jedno umístění (různá pole, stejné pole, úprava proti smazání), seznamy kontaktů po prvcích, výjimky po výskytech; nejvýš 3 kola;
  - `Uncertain` a `sent` po restartu → `locate`, nikdy `apply` bez předchozího `locate` (FakeProvider počítá volání);
  - `Rejected` u jediného umístění → kompenzační projekce a záznam v žurnálu;
  - ozvěna vlastního zápisu v deltě nepřidá záznam do žurnálu;
  - režie jádra na doručení (Z7) v malém;
  - záplata vytvoření nese `updated` (a změna `updated`, pokud ji klient nedal): `CodecWrite::encode` nemá hodiny a iCalendar bez `DTSTAMP` odmítne s polem `updated` (K4); test, že engine razítko doplní z pevných hodin;
  - `musubi_ical::diff` je jediný zdroj záplaty mezi dvěma kanonickými položkami (`lift` kodeků i sloučení), po položkách jen u map s id (výjimky, účastníci, připomínky).
  - první výjimka, připomínka nebo účastník položky, která žádné nemá, se posílá jako celý člen (`recurrenceOverrides`, `alerts`, `participants`), ne jako ukazatel `recurrenceOverrides/<klíč>`: kanonický JSON prázdné mapy vynechává a ukazatel do neexistujícího rodiče je podle RFC 8984 `invalidPatch` (K4 ho odmítne s ukazatelem); `diff` to tak už posílá
- **Závisí na:** K1, K3.
- **Souběžně:** K4, K5, K6. Dva pracovníci: doručování a nejistota (`deliver.rs`) a sloučení (`merge.rs`).

### K8. RSVP a změny organizátora

- **Cíl:** kapitola 5.5.
- **Crates:** `musubi-engine`, `musubi-google`, `musubi-dav`, `musubi-ical` (záplata `PARTSTAT`).
- **Přijetí:** scénáře `rsvp_*` a `organizer_*` (kapitola 8); API povolí změnu `participationStatus` jen u `ATTENDEE` vlastního účtu (kodek K4 zapíše `PARTSTAT` libovolného existujícího účastníka, adresu účtu nezná) — test, že změna cizího účastníka vrátí chybu dřív, než dojde ke kodeku; `no_scheduling_channel` před přijetím u kolekce bez plánování s účastníky; Google nikdy `sendUpdates=none` u události s účastníky (test na falešném serveru čte parametr); kanál účastníka v odpovědi API; chování podle výsledků T9 zapsané do kapitoly 14.6 návrhu.
- **Závisí na:** K5, K6, K7, T9.
- **Stav:** T9 hotovo 12. 12. 2026 ([live-t9.md](../research/phase3/live-t9.md)). Google RSVP vlastního účastníka, `not_own_attendee` (i výměnou celého `participants`), `no_scheduling_channel` pro nového účastníka, `channel` u kolekcí v `GET /v1/collections` a převzetí resetu odpovědí po změně času: testy `musubi-engine` (`attendee.rs`) a `musubi-syncd` (`tests/write.rs`). Zbývá (`shortcut:`): CalDAV nezjišťuje adresu účtu ani podporu RFC 6638, takže tam se odpověď nezapisuje a kanál je `none`. Scénáře `rsvp_*` a `organizer_*` jsou v konformační sadě (S8); cíle CalDAV z nich vynechají `rsvp_own_reply` a `organizer_invite` s vypsaným důvodem, který kontroluje test, a `organizer_invite_unscheduled` u nich ověří `no_scheduling_channel`.

### K9. Server

- **Cíl:** spojit vše v `musubi-syncd`.
- **Crates:** `musubi-syncd` (`write.rs`, `read.rs`).
- **Hotovo:**
  - `POST /v1/mutations` s povinnou hlavičkou `Idempotency-Key`, tělo: entita (nebo kolekce u vytvoření), druh mutace, `base_rev`, záplata; odpověď `202` s `mutation`, `position`, `entity`; `?wait=primary|all&timeout_ms=` (nejvýš 30 s) vrátí výsledek doručení, nebo `202` po vypršení;
  - `GET /v1/mutations/{id}` (stav po umístěních; `410 lost_in_restore` pro pozici ztracenou obnovou, kapitola 3.5);
  - `POST /v1/mutations/{id}/resolve` pro doručení `uncertain` s kandidáty (Tasks, kapitola 5.3): `adopt` = spárovat s vybranou kopií, `resend` = poslat znovu s rizikem duplicity. Jiné doručení než `uncertain` vrátí `409`;
  - stav doručení u umístění a souhrn u entity v `GET /v1/entities` a v proudu změn (záznam žurnálu `ChangeTarget` placement, už v modelu);
  - kontrola mutací: `participants/*/participationStatus` jen u vlastního `ATTENDEE` účtu (K8), jinak `422` s polem;
  - dokumentace API: první výjimka, připomínka nebo účastník se posílá jako celý člen (prázdné mapy kanonický JSON vynechává, RFC 8984), ukazatel pod chybějícího rodiče vrátí `422` s ukazatelem;
  - `GET /v1/conflicts?entity=…` a `POST /v1/conflicts/{id}/resolve` (vrátit poraženou hodnotu = nová mutace);
  - `?after=<position>` u `range`, `changes` a výpisů (kapitola 4.4);
  - `?after=` je implementované jako `?position=`, protože `after` je už stránkovací kurzor `GET /v1/entities`;
  - přijetí jen po skončení replaye tenanta (do té doby `503`).
- **Přijetí:**
  - e2e: vytvoření události proti falešnému Googlu, Radicale a falešnému iCloudu, `wait=primary` vrátí `synced`; změna v proudu změn se stavem `pending` a pak `synced`;
  - `Idempotency-Key` chybí → `400`; stejný klíč, jiné tělo → `422`;
  - `409 stale_revision` s aktuální revizí v těle;
  - zápis do kolekce účtu bez zápisových scope → mutace `failed missing_scope` a účet `missing`;
  - API klíč tenanta A nezapíše do entity tenanta B (test autorizace);
  - heslo DAV a tokeny se neobjeví v odpovědi ani v logu na úrovni `trace` (test fáze 2 rozšířený o zápisovou cestu).
- **Závisí na:** K3, K5, K6, K7.
- **Souběžně:** K8.

### K10. Důkaz

- **Cíl:** kritéria z kapitoly 1.
- **Hotovo:**
  - všechny scénáře z kapitoly 8 proti všem cílům, job `conformance`;
  - `crash_write`: `kill -9` celé binárky během zápisové zátěže (vytvoření, úpravy, konflikty, chyba `TimeoutAfterCommit`) proti falešnému Googlu a falešnému DAV, 200 kol v PR a 1 000 v nightly; ověření: každá potvrzená mutace má právě jeden objekt u poskytovatele (počítadla falešných serverů), žádný objekt bez umístění;
  - `crash_replay`: bod pádu mezi krokem 1 a 2 promítnutí; před replayem se vloží stránka příjmu, která změní tutéž entitu; po restartu replay běží jako první, u poskytovatele nevznikne kopie bez umístění ani duplicita. Varianta s úpravou pravidla je označená `#[ignore = "fáze 5"]`;
  - benchmarky Z1–Z8 (kapitola 12.2);
  - K2 rozšířený na `outbox.db` a `main.db` a zopakovaný.
- **Přijetí:** CI zelené na všech jobech; Z2 v cíli; seznam přeskočených scénářů odpovídá tabulce v kapitole 8.
- **Závisí na:** K2, K8, K9.

### K11. Živá kontrola fáze 3 (spouští koordinátor)

- **Cíl:** celý `musubi-syncd` proti testovacímu účtu Google (Calendar, Tasks, People) a iCloudu (CalDAV, CardDAV). Zápisy dělá **Musubi**, a to jen do kalendáře, seznamu úkolů a kontaktů, které kontrola sama založí; po kontrole je smaže. Účastníci jen adresy, které vlastní uživatel (jako T9).
- **Kroky:** vytvoření, úprava a smazání pro každý druh; konflikt vyvolaný změnou v UI poskytovatele mezi přijetím a doručením (pozdržené doručení přes ladicí přepínač); nejisté vytvoření vyvolané odpojením sítě po odeslání (`iptables` na loopback proxy, nebo proxy, která zahodí odpověď); RSVP a změna času organizátorem; měření „zápis potvrzený poskytovatelem" (medián a p95 z aspoň 50 zápisů na poskytovatele; celkový čas se hlásí a sleduje proti předchozí kontrole, brána je režie jádra Z2).
- **Výstup:** `docs/research/phase3/live-k11.md`; odchylky jako nové úkoly. Odchylka, která mění kontrakt, se opraví před K12.
- **Závisí na:** K10.

### K12. Kontrakt v0.1

- **Cíl:** kapitola 6.
- **Hotovo:** `docs/contract/v0.md` kapitoly 2, 3, 5 a 6 doplněné o zápisy a výsledky K10 a K11; seznam živě neověřeného (pravděpodobně Tasks `If-Match`, iCloud RSVP); `contract_freeze` a `contract_additive` zelené. Pokud K11 vynutila lámající změnu, vznikne místo toho `docs/contract/v1.md` podle pravidel v0.
- **Přijetí:** K10 a K11 prošly; CI zelené.
- **Stav:** hotovo 12. 12. 2026. K11 lámající změnu nevynutila, `v1.md` nevzniká; `docs/contract/v0.md` kapitoly 2, 3 a 6, seznam živě neověřeného v kapitole 3. Tasks `If-Match` u úpravy je ověřené živě (live-k11.md 10.9).
- **Závisí na:** K11.

## 11. Rozsah

### 11.1 Co běží živě a kdy

| Test | Kdy | Účty | Co smí zapisovat |
| --- | --- | --- | --- |
| T13 | hned, před přijetím K5 | testovací účet Google (stávající) | jen kalendář, seznam úkolů a kontakty, které T13 založí |
| T14 | hned, před přijetím K6 | Apple ID od uživatele (stávající) | jen kalendář `musubi-t14` a kontakty, které T14 založí |
| T9 | hned, jakmile vlastník dodá druhý účet Google a adresu mimo Google (akce vlastníka před K8); před přijetím K8 | testovací účet Google + druhý testovací účet + adresa mimo Google, kterou vlastní uživatel | jen kalendář, který T9 založí; pozvánky jen na tyto adresy |
| K2 ruční běh `dm-log-writes` | při přijetí K2 a v K10 | žádné | VM |
| K11 | po K10 | Google a iCloud jako výše | jen objekty, které K11 založí |

Skripty T9, T13 a T14 jsou mimo repozitář (jako T10, T11 a K13b), čtou hesla a tokeny ze souborů 0600 a nikdy z argumentů. Fixtures jsou anonymizované.

### 11.2 Mimo rozsah fáze 3

- Více umístění jedné entity, kopie, role `copy` a `peer`, rozeslání, ochrana proti smyčkám přes umístění, „smazat všude" s více umístěními, připojení a odpojení existující položky, značky u poskytovatelů pro obnovu vazeb (fáze 4, kapitola 12 návrhu).
- Pravidla, jejich vyhodnocení při promítnutí, doručení odvozená z pravidel, varianta crash testu replaye s úpravou pravidla (fáze 5).
- Místní účastníci, schránka jádra, kanál `core`, `SCHEDULE-AGENT=CLIENT`, REFRESH, iMIP, T12 (fáze 6).
- Zápis odpovědi za jiného účastníka organizátorem (O6; fáze 6).
- Microsoft Graph (fáze 7).
- Cíl latence přijetí jako brána a měření na referenčním stroji s PLP (vydání 1.0).
- „Tento a následující" (rozhodnuto 29. 11. 2026: mimo fázi 3), přesun mezi kolekcemi, založení a smazání kolekce (iCloud vrací obsah smazaného kalendáře při novém založení na stejné URL, live-k13.md 4.5), skupiny kontaktů, fotky kontaktů.
- Průběžný odvoz WAL a accept logu do úložiště objektů.
- `restore --replay-log`: přehrání záznamů logu nad obnovenou pozicí outboxu místo jejich zahození, když je log pro tenanta úplný a control plane se shoduje (kapitola 3.5).
- Vlastní runner s rootem pro automatický test výpadku napájení v nightly (odloženo, rozhodnutí 7).
- PostgreSQL.

## 12. CI, benchmarky, rizika, rozhodnutí

### 12.1 CI

| Job | Změna |
| --- | --- |
| fmt, clippy, deny | beze změny |
| test | `acceptlog_*` (včetně `acceptlog_flush_after_recovery`, `acceptlog_outbox_ahead`, `acceptlog_segments`, `acceptlog_tombstone`, `acceptlog_idem_handoff`), `accept_crash` (200 kol), `read_your_writes`, migrace `MAIN_V4`/`OUTBOX_V1`/`CONTROL_V3`, `acceptlog_restore`, `acceptlog_one_sync_per_batch`, `contract_freeze` s `write.rs`, `contract_additive` |
| conformance | zápisové scénáře z kapitoly 8 proti falešnému Googlu, falešnému DAV a Radicale |
| bench-smoke | Z1, Z2, Z4, Z7 v malém měřítku (časy s faktory z kapitoly 6.5 plánu fáze 1, počty požadavků Z2 bez úlevy; u Z2 a Z7 jen medián); B3, B3t a D2 dál |
| nightly | `accept_crash` 1 000 kol, `crash_write` 1 000 kol, `crash_replay`, plné Z1–Z8 |
| powerloss (nový) | nightly a `workflow_dispatch`; LazyFS, 200 kol (kapitola 9); podmíněný výsledkem K2 |

### 12.2 Benchmarky

Čísla z jednoho stroje a z jednoho běhu se uvádějí s HW a FS (jako fáze 1 a 2). Spike měřil na btrfs nodatacow a spotřebitelském NVMe bez PLP.

| Benchmark | Co měří | Rozpočet |
| --- | --- | --- |
| Z1 | latence přijetí v produkčním kódu: 1 a 16 tenantů, se `Sent` a `Outcome`, a během importu téhož tenanta; p50, p99, p99,9, příkazů na `fdatasync` | **jen měří a hlásí** (rozhodnutí vlastníka); kritérium vydání 1.0: s PLP p99 pod 10 ms, během importu pod 20 ms. Hrubá regrese proti spiku (16 tenantů p99 10,6–13,4 ms) nad 2× na stejném stroji je chyba k prošetření, ne brána |
| Z2 | režie jádra u zápisu potvrzeného poskytovatelem: od `POST` po `synced` minus čas, který požadavky zápisu strávily u (falešného) poskytovatele. Falešný Google a falešný DAV s odezvou podle K11 (Calendar 350 ms, Tasks 250 ms, People zápis 1 600 ms, DAV `PUT` 450 ms a `GET` 220 ms, vše ± 20 %), počet požadavků na zápis se hlásí zvlášť | **režie p95 pod 150 ms, medián pod 50 ms; nejvýš 2 požadavky na vytvoření nebo úpravu a 1 (Google) nebo 2 (People) na smazání** (brána fáze 3) |
| Z3 | viditelnost: od `202` po promítnutí (`meta.projected` ≥ pozice), v klidu a během importu | v klidu měří se (kapitola 5.1: „typicky hned"); během importu **(neměřeno)**, zveřejní se rozdělení |
| Z4 | cena záznamu o potvrzení: Z1 se záznamem v zápisu další dávky a bez něj (ladicí přepínač); `fdatasync` na dávku pod souvislou zátěží; řídký provoz (příchod po 1–20 ms), kde požadavek může čekat na `fdatasync` nečinného vyprázdnění; podle toho se nastaví `commit_idle` | pod zátěží jeden `fdatasync` na dávku (hlídá test `acceptlog_one_sync_per_batch`); přírůstek p99 v souvislé zátěži nejvýš 0,5 ms **(neověřeno)**, řídký provoz se měří a hlásí |
| Z5 | rotace: p99 přijetí během rotace, bariéry a mazání segmentu proti běhu bez rotace; cena `idem_lookup` | přírůstek p99 nejvýš 2 ms **(neověřeno)** |
| Z6 | replay při otevření tenanta s 10 000 nepromítnutými mutacemi; obnova logu se 64 MiB segmentem; nejhorší sken utrženého konce (`max_write` smetí s platnými CRC kandidáty po bajtech) | otevření tenanta pod 2 s, obnova uzlu pod 5 s **(neověřeno)** |
| Z7 | režie jádra na doručení bez času u poskytovatele (falešný server s nulovou odezvou) | p50 pod 15 ms a p99 pod 20 ms (kapitola 5.1: vlastní režie pod 20 ms) z 2 000 zápisů, v bench-smoke jen medián s volnou mezí; v plném běhu se obojí posuzuje, jen když samotný disk zvládne tytéž synchronizace pod polovinou meze, jinak NOT VALID (kapitola 6.5 plánu fáze 1) |
| Z8 | konflikt: `412` → načtení → sloučení → zopakování | měří se; očekávají se tři požadavky a režie jádra jako Z7 |

Úprava nebo smazání úkolu Googlu, který od posledního čtení posunulo vložení jiného úkolu, stojí záměrně tři požadavky (`412` → `GET` → zápis; rozhodnutí vlastníka, K11 10.9).

Z2 podrobněji (přijaté znění `docs/research/phase3/live-k11.md` 10.7, rozhodnutí vlastníka): čas u poskytovatele měří falešný server sám u každého požadavku. K zápisu patří jen jeho vlastní požadavky, které začaly mezi `POST` a `synced`: zápis sám (`POST` na místo vložení, `PUT`, `PATCH` nebo `DELETE` objektu) a čtení objektu, který zapsal (jeho `GET` nebo multiget, který ho jmenuje); ozvěnu ani čtení na pozadí Z2 nepočítá ani neodečítá. Čas u poskytovatele sčítá ty z nich, které skončily do `synced`, překryvy jednou. Před každým zápisem a po `synced` benchmark počká, až u falešného serveru žádný požadavek neběží. Dotazování na pozadí i push jsou po dobu měření vypnuté a první zápis počká na rozdílové čtení, které uzel spustí hned po úplném, aby se se zápisem v uzlu nepotkalo. Úkol Googlu se mezi vytvořením a úpravou nebo smazáním neposune, takže tři požadavky posunutého úkolu Z2 neměří. Cíle: Google Calendar, Tasks a People, CalDAV a CardDAV, u každého vytvoření, úprava a smazání. Odezvy, které K11 nejmenuje: ostatní požadavky Googlu jako Calendar (350 ms), ostatní požadavky DAV jako `GET` (220 ms), DAV `DELETE` jako `PUT` (450 ms; K11 10.6: surové smazání v iCloudu 418–452 ms). Smazání v DAV (obecný profil, podmíněný `DELETE`) má mez 1 jako Google.

Doplňkové, ne brána: živý celkový čas z K-kontroly (K11 10.6: Google medián 365 ms a p95 1,7 s, iCloud medián 560 ms a p95 0,8 s) se hlásí u každé živé kontroly a sleduje proti předchozí.

Měří binárka `crates/musubi-testkit/src/bin/bench.rs` (nové podpříkazy `z1`…`z8`) nad `musubi-syncd` jako procesem; Z1, Z4 a Z5 i přímo nad `acceptlog` bez HTTP, aby šla čísla porovnat se spikem.

### 12.3 Rizika

| # | Riziko | Zmírnění |
| --- | --- | --- |
| R1 | Záznam o potvrzení dávky N leží v zápisu dávky N+1 (rozhodnutí 8). Poslední potvrzená dávka bez `C` se pozná jen podle CRC záznamů a hranic dávky, takže (a) její poškození médiem před dalším zápisem a (b) ztrátu konce souboru na úrovni souborového systému v rozsahu jednoho zápisu obnova odřízne jako utržený konec. (c) Disk, který nedodržuje FLUSH a FUA, ztratí i data pokrytá `fdatasync`. Mezi souvislou zátěží a nečinností může požadavek počkat na `fdatasync` nečinného vyprázdnění | pravidla obnovy z kapitoly 3.2 s důkazem pozdějším zápisem (`w`); okno je jen `commit_idle` a jeden `fdatasync`; delší ztrátu konce zastaví mez `TailTooLong`; kontrola `OutboxAheadOfLog` zastaví start místo tichého odříznutí vždy, když aplikátor dávku stihl zapsat; (c) je podmínka nasazení (proposal 4.4). K2 ověří každý řádek tabulky při výpadku; Z4 měří řídký provoz. Ponechaný konec bez `fdatasync` po `kill -9` (nález H1 z revize plánu) není zbytkové riziko, ale opravená chyba: kapitola 3.2, bod 7. Když K2 najde nesoulad, nastoupí náhradní návrh se dvěma `fdatasync` (samostatný `.commit`, potvrzení až po něm) a schválí ho vlastník |
| R2 | LazyFS nepoběží na hostovaném runneru (FUSE) | rozhodnuto: stačí ruční `dm-log-writes` ve VM, který spouští koordinátor při K2, K10 a po každé změně `acceptlog`, s výsledkem v `powerloss.md`; mezi běhy chybí automatická kontrola výpadku. Runner s rootem je odložený |
| R3 | Vrstva záplat tiše poškodí data (kódované hodnoty, výjimky) | odmítání `ENCODING`/`CHARSET`, re-parse uvnitř vrstvy, property test, fixtures z iCloudu |
| R4 | iCloud: prohozené hvězdičky, přepis těla, vzkříšení obsahu smazaného kalendáře | profil bez hvězdiček, jména z id umístění, `GET` před opakovaným vytvořením, základ vždy z těla po `PUT`; kolekce se nezakládají ani nemažou |
| R5 | iCloud CardDAV `If-Match` → `403` (I1) | T14; při potvrzení `GET` + porovnání těsně před `PUT` a `conditional_update: None` v popisu; zbytkové okno souběhu přiznané v `v0.md` |
| R6 | Google Tasks: bez klientského id a bez skrytého pole → nejisté vytvoření může skončit duplicitou nebo nejednoznačností | shoda obsahu v okně `updatedMin`; nejednoznačnost = `uncertain` pro aplikaci, engine nikdy nevybírá (rozhodnuto); aplikace rozhodne přes `resolve`. Vlastní úpravy a smazání nalezeného úkolu čekají na `locate` (5.2). Změna nebo smazání přímo v Google Tasks mezi ztracenou odpovědí a prvním úspěšným `locate`: v seznamu je neznámý úkol, vytvoření se znovu nepošle a je `uncertain` s kandidáty (rozhodnuto 22. 12. 2026, 5.3). Zbývá otázka navíc, když neznámý úkol je cizí a vznikl nebo se změnil po odeslání (s rezervou 1 min), nebo byl smazán těsně před ním (delta nese u smazaného jen klíč), nebo když žurnál od odeslání už není. Vypršel-li uložený kurzor (kurzor Google Tasks nevyprší), nebo `Sent` zapsala starší verze bez něj, smazání se nepozná a vytvoření se pošle znovu |
| R7 | Google id kolize neodhalená (O4) | `locate` porovnává obsah; `remote_id_collision` |
| R8 | Živé testy pošlou pozvánku cizímu člověku | účastníci jen adresy uživatele; skript odmítne jinou doménu nebo adresu mimo seznam; objekty jen nově založené |
| R9 | Obnova ze starší zálohy (log napřed před outboxem nebo log chybí) nebo smazání tenanta zastaví start uzlu, nebo uzel znovu použije pozici, kterou klient už má | značka obnovy `meta.restored_at_pos` (kapitola 3.5, povinná v K0), záznamy ≤ `R` se zahodí, `410 lost_in_restore`; náhrobek tenanta v `control.db`; testy `acceptlog_restore` a `restore_older_backup`. Zbytek: mezera 2⁴⁰ pozic při obnově bez logu (`shortcut:` v kapitole 3.5) |
| R10 | Doručení odvozená z pravidel (fáze 5) se `synchronous=NORMAL` ztratí při výpadku, vodoznak přežije | ve fázi 3 nevznikají; fáze 5 je musí poslat přes log nebo bariérou; zapsáno do kapitoly 4.1 a do mimo rozsah. Opačný směr (`main.db` se `FULL` drží vodoznak a řádky konfliktu, krok v `outbox.db` se ztratí): krok 1 promítnutí, který mění doručení (značka zastaralosti, zrušení), se commituje s `FULL` před vodoznakem. Pád mezi `main.db` a značkami zastaralosti v `recompute` a `commit_page` je vyřešený: řádky konfliktu nesou pozice mutací, které nechávají bez čeho doručit (tabulka `conflict_mutations`, `MAIN_V5`, zapsaná v transakci řádků), a doručovač doručení takové mutace bez značky vyřídí jako `conflict`, ne `synced` (`TenantStore::conflicted`; testy `crash_conflict` s bodem `stale-marks` pro `commit_page` a `a_hand_over_conflict_settles_its_delivery_without_the_stale_mark` pro `recompute`). Řádky ze souboru verze 4 pozice nemají (migrace je nepřiřazuje) a spoléhají na značky v `outbox.db` jako dřív |
| R11 | Chyba `fdatasync` a opakování po ní | uzel přestane přijímat a skončí; test s vloženou chybou |
| R12 | Import téhož tenanta drží zapisovatele tenanta, promítnutí zaostává, překryv roste | strop překryvu a `503 accept_backpressure`; Z3 během importu; `?after=` s limitem |
| R13 | Zastavení celého svazku během importu (btrfs, storage.md 4.5.2) zhorší přijetí i doručení | Z1 během importu; doporučení provozovateli: accept log na jiném disku (konfigurovatelná cesta `accept_log_dir` s vlastním zámkem); mechanismus **(neověřeno)**. Oddělený disk logu nezachrání potvrzené a nedoručené mutace při obnově ze zálohy: záznamy do značky obnovy se zahodí (kapitola 3.5); ušetří jen opakované požadavky (`410` místo druhé kopie) |
| R14 | Účty připojené před #47 nemají zápisové scope | `MissingScope` → `failed missing_scope` a `missing` na účtu; opětovný souhlas |
| R15 | Rozsah fáze: zápis pro tři druhy u dvou rodin adaptérů a RSVP | pořadí K5/K6 souběžně po T13/T14; K8 až po T9; „tento a následující" a operace s kolekcemi mimo rozsah |

### 12.4 Otevřené otázky pro vlastníka

Žádné. Všechny otázky návrhu plánu vlastník rozhodl 29. 11. 2026 (kapitola 12.5). Nové otázky z K2 (náhradní návrh se dvěma `fdatasync`) nebo z T13, T14 a K11 (lámající změna kontraktu) přijdou sem.

### 12.5 Rozhodnuto (29. 11. 2026, není-li uvedeno jinak)

| # | Otázka | Rozhodnutí | Kde je zapracované |
| --- | --- | --- | --- |
| 1 | Jméno verze kontraktu | **v0.1**, aditivní. Test zmrazení dostane `write.rs`, test `contract_additive` zůstává. `v1.md` jen při lámající změně | kapitola 6, K1, K12 |
| 2 | Délka okna deduplikace | **24 h** | kapitola 3.3, K0 (`acceptlog_rotation`) |
| 3 | Google Tasks: nejisté vytvoření se dvěma shodnými kopiemi | **`uncertain` pro aplikaci**, engine nikdy nevybírá sám. Aplikace rozhodne přes `resolve` (`adopt`, `resend`). Platí pro kopie, které mohou být naše: úkol, který dočtený výpis uložil před odesláním, naše prokazatelně není a kandidátem se nestane; zbude-li jediná shoda, je to naše vytvoření a nic se nevybírá (upřesněno 23. 12. 2026) | kapitoly 5.3 a 6 (`Located::Ambiguous`), K5, K9, R6 |
| 4 | „Tento a následující" | **mimo fázi 3** | kapitoly 5.4 a 11 |
| 5 | CRC-32, nebo CRC-32C | **CRC-32 ze spiku**, žádná nová závislost | kapitola 2 |
| 6 | Výchozí čekání `?after=` | **2 s**, pak `503 projection_lagging`. `?after=` je implementované jako `?position=`, protože `after` je už stránkovací kurzor `GET /v1/entities` | kapitola 4.4 |
| 7 | Důkaz výpadku, když LazyFS na runneru nepoběží | stačí **ruční `dm-log-writes` ve VM** s výsledkem v `powerloss.md`; runner s rootem je odložený | kapitola 9, K2, R2, kapitola 11 |
| 8 | Cena záznamu o potvrzení | záznam o potvrzení dávky N se zapíše **s daty dávky N+1 pod jejich `fdatasync`**, na cestě potvrzení žádný druhý `fdatasync`. Nečinné vyprázdnění samostatným `C`. Potvrzení po `fdatasync`, který dávku udělá trvalou. Záznam slouží jen obnově. Poslední potvrzená dávka bez `C` se neodřízne, když je neporušená (CRC záznamů a hranice dávky). Pravidla zastavení a odříznutí ověří K2; při nesouladu náhradní návrh se dvěma `fdatasync` (R1) | kapitoly 3.1 a 3.2, K0, K2, Z4, R1 |
| 9 | Účty pro T9 | **akce vlastníka před K8:** druhý testovací účet Google a adresa mimo Google, kterou vlastník vlastní | K8, kapitola 11.1 (T9) |
| 10 | Obnova ze starší zálohy, log napřed před outboxem (nová položka) | **povinná značka obnovy v K0** (`meta.restored_at_pos`). Záznamy logu do značky se zahodí, ne znovu aplikují. Okno deduplikace obnovu nepřežije. Ztracená potvrzení vrátí `410 lost_in_restore` v intervalu (`restored_from`, `R`]; s logem i opakovaný požadavek se ztraceným klíčem. Log pozadu zastaví `restore`. Testy `acceptlog_restore` a `restore_older_backup`. Přehrání logu (`restore --replay-log`) je pozdější volba | kapitola 3.5, K0, K9, R9, R13, kapitola 11.2 |
| 11 | Google Tasks: ztracená odpověď na vytvoření a v seznamu neznámý nový nebo změněný úkol (22. 12. 2026, varianta A) | **znovu neposílat**, `uncertain` s kandidáty, rozhodne uživatel; bez neznámého úkolu se dál posílá znovu. Prokazatelně cizí úkoly se nenabízejí | kapitola 5.3, R6 |
