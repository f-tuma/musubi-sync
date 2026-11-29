# Fáze 3: Zápisy — implementační plán

Stav: návrh plánu, 29. 11. 2026. Vychází z [návrhu architektury, revize 7](../architecture/proposal.md) (kapitoly 3.5, 4.3, 4.4, 5.1, 5.5, 6, 11.1, 12.5, 14.6), z [plánu fáze 1](phase1.md) (kapitola 3.3, tvar operací outboxu), z [plánu fáze 2](phase2.md) (kapitoly 3.8 a 3.9), z [storage.md](../research/phase0/storage.md) (sekce 4.5.2, doporučení 3), z [providers.md](../research/phase0/providers.md) (O4–O8, G11, G13, I1, I2, T9), z [calcard.md](../research/phase0/calcard.md) (vrstva záplat) a ze živých zpráv fáze 2 ([live-k10.md](../research/phase2/live-k10.md), [live-k13.md](../research/phase2/live-k13.md), [live-icloud.md](../research/phase2/live-icloud.md), [live-google-tasks-people.md](../research/phase2/live-google-tasks-people.md)). Co není ověřené, je označeno **(neověřeno)**. Rozhodnutí vlastníka z 29. 11. 2026 (kapitola 5.1 návrhu) plán neotevírá. Otevřené otázky návrhu plánu vlastník rozhodl 29. 11. 2026. Odpovědi jsou zapracované do kapitol a záznam je v kapitole 12.5.

## 1. Cíl a kritéria hotovosti

Fáze 3 dává primitivu zápisy: aplikace pošle mutaci entity, jádro ji trvale přijme a doručí na **jedno** umístění u Googlu (Calendar, Tasks, People) nebo u DAV (obecný profil a iCloud). Zápis je podmíněný, konflikt se sloučí po polích, nejistý výsledek se řeší pozorováním a po pádu nevznikne duplicita. Přijetí jde přes sdílený accept log uzlu v prostém souboru (rozhodnutí vlastníka 29. 11. 2026).

Vstupní podmínka z kapitoly 11.1 návrhu (změřené přijetí pod souběhem) splněná není a vlastník ji z brány fáze 3 přesunul: cíl latence přijetí (p99 pod 10 ms při 16 tenantech, pod 20 ms během importu téhož tenanta) je **kritérium vydání 1.0** na referenčním stroji s diskem s PLP. Fáze 3 ho měří a hlásí (benchmark Z1), ale nehlídá jako bránu.

| Kritérium | Kde se dokazuje |
| --- | --- |
| přijetí přes sdílený accept log v prostém souboru s group commitem; potvrzení až po `fdatasync` | testy `musubi-store-sqlite::acceptlog`, K0 |
| záznam o potvrzení dávky N zapsaný s daty dávky N+1 pod jejich `fdatasync`, bez druhého `fdatasync` na cestě potvrzení; poškozená potvrzená dávka zastaví start, utržený nepotvrzený konec se odřízne | test poškození (`acceptlog_corruption`), počítadlo `fdatasync` na dávku, K0; výpadek napájení K2 |
| obnova ze starší zálohy (log napřed před obnoveným outboxem) uzel nezastaví a žádnou pozici nepoužije znovu | `acceptlog_restore` (K0), `restore_older_backup` (K9) |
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
| zápis potvrzený poskytovatelem p95 pod 1 s proti falešnému serveru s realistickou odezvou | benchmark Z2, K10 |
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

Kontrolní součet záznamů logu: spike má vlastní CRC-32 (`spikes/storage-bench/src/acceptgc.rs`, `crc32`). Produkční kód ho převezme jako funkci v `acceptlog` (asi 20 řádků). **Rozhodnuto 29. 11. 2026:** zůstává CRC-32 bez nové závislosti; formát nese verzi v hlavičce segmentu.

## 3. Přijetí: sdílený accept log

Vychází ze spiku `filelog` (storage.md 4.5.2). Spike (režim `filelog` v `spikes/storage-bench/src/acceptgc.rs`, soubor `accept-log.log`) ověřil formát a obnovu po `kill -9`; čte celý log do paměti a nedělá rotaci, okno deduplikace, záznam o potvrzení mimo dávku ani test výpadku napájení. To dodává fáze 3.

### 3.1 Soubory a formát

```
<data>/accept-log/
  seg-<first_pos:020>.log      záznamy dávek a záznamy o potvrzení, pouze připojování
```

Soubor `.commit` vedle segmentu není: záznam o potvrzení leží v témže souboru, aby ho pokryl `fdatasync` další dávky (rozhodnutí 8, kapitola 12.5).

- **Hlavička každého záznamu:** délka (u32), CRC-32 přes délku i obsah, typ (`Data` nebo `Commit`), příznaky `batch_end` (poslední záznam dávky) a `write_end` (poslední záznam jednoho volání `write`) a `w` (u32, pořadí zápisu v segmentu: s každým voláním `write` vzroste o 1, nový segment začíná od 0). Segmenty se nerecyklují. Každý je nový soubor a předalokované místo je nulové, takže v souboru nejsou platné záznamy z dřívějška.
- **Datový záznam** (jako spike): pozice (u64, globální, nikdy znovu nepoužitá), první pozice dávky, tenant, druh příkazu (`Accept`, `Sent`, `Outcome`; ve spiku `Accept`, `Sent` a `Result`), id doručení nebo tělo mutace, klíč idempotence a hash požadavku. **Příznak konce dávky ze spiku zůstává:** pro poslední dávku je to jediná hranice, kterou obnova má.
- **Záznam o potvrzení `C(N)`** (pevná délka): první a poslední pozice dávky N a CRC-32 všech bajtů záznamů dávky N v souboru. Tvrdí, že dávka N je trvalá a potvrzená, a proto se smí zapsat až poté, co `fdatasync` pokrývající dávku N vrátil Ok.
- **Pořadí zápisů (jeden zapisovač, sekvenčně):** zápis `W(N+1)` = `C(N)` + záznamy dávky N+1 v jednom volání `write`, potom jeden `fdatasync`. Záznam o potvrzení dávky N tak pokryje `fdatasync` dávky N+1 a na dávku připadá **jeden** `fdatasync`, stejně jako ve spiku. První dávka segmentu před sebou žádné `C` nemá.
- **Potvrzení se nemění:** odpověď na dávku N odchází po `fdatasync`, který dávku N udělá trvalou (pokrývá `W(N)`). Potvrzení na záznam o potvrzení nečeká. Záznam slouží jen obnově, aby rozlišila „potvrzená dávka je poškozená" od „nepotvrzený konec je utržený" (kapitola 3.2).
- **Nečinné vyprázdnění:** když po potvrzení dávky N nepřijde během okna skupiny (`commit_idle`, výchozí 1 ms **(neověřeno, K0 ho nastaví podle Z4)**) žádný příkaz, zapisovač zapíše samostatné `C(N)` jako vlastní zápis a zavolá `fdatasync`. Na cestě potvrzení dávky N to není. Příkaz, který přijde během tohoto `fdatasync`, na něj počká nejvýš jednou. Platí to jen pro řídký provoz a Z4 to měří. Když příkaz přijde dřív, než se samostatné `C(N)` zapíše, odejde `C(N)` s jeho dávkou.
- **Zapečetění segmentu při rotaci:** samostatné `C` poslední dávky a `fdatasync`, teprve potom nový segment a `fsync` adresáře. Každý segment kromě posledního proto končí platným `C` své poslední dávky.
- Dávka má nejvýš 256 záznamů (jako spike). Další dávku tvoří příkazy, které přišly během `fdatasync` předchozí dávky.
- Pod souvislou zátěží je počet `fdatasync` roven počtu dávek, k tomu jen nečinná vyprázdnění a zapečetění při rotaci. Test v K0 to hlídá počítadlem (kapitola 12.2, Z4).

### 3.2 Obnova při startu (selhává zavřeně)

**Model chyb:** výpadek napájení zachová všechno, co pokryl dokončený `fdatasync`. Z posledního zápisu `W_last`, jehož `fdatasync` nedoběhl, může přežít libovolná podmnožina stránek (ne nutně začátek). Zbytek jsou nuly, nebo při `data=writeback` staré bloky smazaných souborů. Poškození už trvalých dat médiem do modelu výpadku nepatří. Obnova ho přesto zastaví všude, kde má důkaz, že data byla potvrzená, a nikdy je tiše neodřízne.

**Klíčový fakt:** zapisovač pošle zápis `w+1` až poté, co `fdatasync` zápisu `w` vrátil Ok. **Platný záznam z pozdějšího zápisu tedy dokazuje, že všechny dřívější zápisy byly trvalé a jejich dávky potvrzené.**

1. Segmenty se projdou vzestupně a musí na sebe navazovat pozicí; díra zastaví start. Každý segment kromě posledního musí být bez poškození a končit platným `C` své poslední dávky, jinak se start zastaví. Zapečetění předchází založení dalšího segmentu, takže při výpadku napájení tento stav nevznikne.
2. Poslední segment se čte po záznamech. U každého platného `C(N)` musí sedět rozsah pozic a CRC dávky N. Neshoda zastaví start: `C(N)` vzniklo až po `fdatasync` dávky N, takže dávka byla potvrzená a teď je poškozená.
3. Na prvním místě `o`, kde záznam neprojde (špatná délka, CRC, nuly, porušené pořadí pozic nebo `batch_first`), obnova určí zápis, do kterého `o` patří. Je-li poslední platný záznam `L` před `o` označený `write_end`, je to `w_d = w(L) + 1`, jinak `w_d = w(L)`. Za `o` pak hledá platné záznamy (posun po bajtech, platné CRC, známý typ a pozice nad pozicí `L`). Podmínka na pozici vyřadí staré bloky smazaných segmentů, protože pozice se nikdy neopakují.
   - **Najde záznam s `w > w_d`**: zápis `w_d` byl trvalý, poškozený bajt leží v potvrzených datech a **start se zastaví** (`DamagedAckedBatch`). Patří sem i poškozené `C(N)` uprostřed souboru, za nímž následuje další zápis.
   - **Nenajde nic, nebo jen záznamy téhož zápisu `w_d`**: místo `o` leží v utrženém posledním zápisu a následuje **odříznutí**. Soubor se zkrátí na konec poslední úplné dávky před `o` (je-li `L` konec dávky, na `o`; jinak na začátek dávky, do které `L` patří) a pak `set_len` a `fsync` souboru. Zbytek posledního zápisu se zahodí, i když obsahuje celé platné záznamy: jeho `fdatasync` nedoběhl, takže z něj nic potvrzené nebylo.
4. **Poslední dávka bez záznamu o potvrzení se neodřízne, pokud je neporušená.** Byla trvalá a potvrzená, jen `C` se ještě nezapsalo (výpadek před dalším zápisem nebo před nečinným vyprázdněním). Neporušená znamená: všechny záznamy mají platné CRC, pozice navazují na předchozí dávku, `batch_first` je shodné, záznamů je nejvýš 256 a poslední má `batch_end`. **U této dávky obnova stojí jen na CRC záznamů a na hranicích dávky.** Neúplná dávka (bez `batch_end`) je utržená, a tedy nepotvrzená: kdyby `fdatasync` jejího zápisu doběhl, byla by celá. Odřízne se podle bodu 3.
5. Ponechat neporušenou dávku, která potvrzená nebyla (soubor přežil celý, ale `fdatasync` nedoběhl), je bezpečné. Klient odpověď nedostal a opakovaný požadavek se stejným klíčem dostane původní pozici (kapitola 3.3).
6. Start dál zastaví: chyba čtení kromě chybějícího adresáře; záznam tenanta, kterého control plane nezná ani nemá jako smazaného (kapitola 3.4); klíč idempotence zapsaný v logu dvakrát; outbox tenanta, jehož `meta.applied` je pod pozicí před začátkem nejstaršího segmentu. Záznamy s pozicí do značky obnovy `meta.restored_at_pos` v `control.db` se proti control plane nekontrolují ani nepřehrávají (kapitola 3.5).
7. Potom uzel pokračuje pozicí za posledním ponechaným záznamem a každému tenantovi přehraje záznamy nad jeho `meta.applied` (ve stejné transakci posune `meta.applied`). Replay je idempotentní.

**Co zastaví start a co se odřízne.** K2 ověří každý řádek při skutečném výpadku napájení:

| Stav na disku | Výsledek |
| --- | --- |
| poškozený záznam nebo neshoda CRC dávky, kterou pokrývá platné `C` | zastavení |
| poškozený bajt, za nímž je platný záznam pozdějšího zápisu (`w > w_d`) | zastavení |
| ne-poslední segment poškozený nebo nezapečetěný; díra v pozicích mezi segmenty | zastavení |
| poslední dávka neporušená, `C` chybí | ponechá se (je potvrzená, nebo neškodně celá) |
| poslední dávka neporušená, `C` za ní utržené (smetí, nuly) | dávka se ponechá, utržené bajty se odříznou |
| utržené `C(N)` na začátku posledního zápisu, dávka N před ním neporušená | `C(N)` a zbytek posledního zápisu se odříznou, dávka N zůstane (bod 4) |
| poslední dávka neúplná nebo s chybou CRC, za ní nic platného z pozdějšího zápisu | odřízne se celá |
| neúplný konec souboru, nuly za koncem dat | odříznou se |

**Zbytkové riziko (R1):** poškození médiem v posledním zápisu, za kterým ještě žádný další zápis není (dávka potvrzená, `C` nezapsané), obnova nerozliší od utrženého zápisu a dávku odřízne. Okno trvá od potvrzení dávky do dalšího zápisu nebo do nečinného vyprázdnění (`commit_idle` a jeden `fdatasync`). Při samotném výpadku napájení návrh potvrzenou dávku neztratí. Náhodná shoda smetí s platným záznamem pozdějšího zápisu (řádově 2⁻³² na zkoušený posun) vede jen k zastavení, nikdy ke ztrátě.

**Náhradní návrh, kdyby K2 našla nesoulad.** Pokud test výpadku ukáže stav, kdy tato pravidla odříznou potvrzenou dávku nebo zastaví start po běžném výpadku, vrátí se K0 k návrhu se dvěma `fdatasync`: samostatný soubor `.commit`, potvrzení až po jeho `fdatasync` a zřetězení dat dávky N+1 se synchronizací `C(N)` ve dvou vláknech. Cenou je druhý `fdatasync` na cestě potvrzení (R1, změří ho Z4). Přechod na tento návrh schvaluje vlastník, protože jde proti rozhodnutí 8.

Chyba `fdatasync` za běhu není opakovatelná: uzel přestane přijímat a skončí (po vzoru PostgreSQL po „fsyncgate"). Opakovaný `fsync` po chybě nic nezaručuje **(neověřeno pro btrfs, ext4 i XFS; chování kernelu po chybě zápisu se mezi verzemi liší)**.

### 3.3 Rotace a okno deduplikace

- **Rotace:** nový segment, když aktuální přesáhne 64 MiB nebo 1 h (výchozí hodnoty, konfigurovatelné jen v testech). Nový segment se založí s `fsync` adresáře; nejnovější segment se nikdy nemaže, takže další pozice je vždy odvoditelná z logu.
- **Mazání segmentu:** segment S jde smazat, až všichni tenanti se záznamy v S mají `meta.durable` ≥ poslední pozice S. `meta.durable` zapisuje zapisovatel outboxu **bariérou trvanlivosti**: jedna transakce se `synchronous=FULL` (v režimu WAL synchronizuje WAL včetně dřívějších transakcí se `synchronous=NORMAL`). Bariéru spouští rotace, ne každé přijetí. Teprve potom `unlink` segmentu i `.commit` a `fsync` adresáře. Tenant otevřený jen kvůli bariéře se zavře podle LRU.
- **Okno deduplikace** (24 h, rozhodnuto 29. 11. 2026; kratší jen v testech s pevnými hodinami) nežije v logu, takže rotaci přežije:
  - klíče přijetí jsou v `outbox.db` (sloupec `mutations.idem_key` s unikátním indexem, `accepted_at`, `request_hash`); zapisuje je aplikátor v téže transakci jako mutaci;
  - zapisovač logu drží v paměti jen klíče záznamů, které aplikátor ještě nezapsal (fronta aplikátoru); kontrola klíče = tato množina ∪ bodový dotaz do `outbox.db` tenanta;
  - opakovaný požadavek se stejným klíčem a stejným hashem dostane původní pozici a odpověď bez nového záznamu v logu; se stejným klíčem a jiným hashem `422 idempotency_key_reused`;
  - klíče starší než okno prořezává zapisovatel outboxu spolu s vyřízenými mutacemi. Po uplynutí okna je stejný klíč nová mutace (dokumentované chování API).

### 3.4 Smazání tenanta

`delete_tenant` zapíše do `control.db` náhrobek tenanta (`tenants.deleted_at`) dřív, než smaže jeho soubory. Obnova logu záznamy tenanta s náhrobkem přeskočí; náhrobek se smí odstranit až po smazání posledního segmentu s jeho záznamy. Bez toho by smazaný tenant zastavil start uzlu (pravidlo „neznámý tenant").

### 3.5 Záloha a obnova ze starší zálohy

Pořadí zálohy zůstává `main.db`, potom `outbox.db` (kapitola 4.4 návrhu). `Storage::backup` v `musubi-store-sqlite` (`storage.rs`) to už dělá a `musubi-syncd/tests/backup.rs` na to čeká. Accept log se nezálohuje. Obnova vrací stav k bodu zálohy: mutace přijaté po záloze jsou v seznamu toho, co obnova ztratí (kapitola 4.4 návrhu). **Značka obnovy je povinná část K0.** Bez ní by obnova starší zálohy zastavila start uzlu (kapitola 3.2, bod 6), nebo by uzel znovu použil pozice, které klienti už mají (riziko R9).

**Dnešní kód.** `musubi-syncd backup` volá `POST /v1/admin/backup` běžícího uzlu: `admin::backup_into` zkopíruje `control.db` přes `VACUUM INTO` a potom tenanty přes `Storage::backup`. `musubi-syncd restore` (`admin::restore` a `fill`) plní jen **prázdný** datový adresář pod jeho zámkem, tenanty kopíruje přes `.<id>.restore.new` a `control.db` jako poslední. Testy: `musubi-syncd/tests/backup.rs` (`backup_during_sync_restores_its_state_and_catches_up_without_duplicates`), `musubi-syncd/tests/ops.rs` (`backup_of_a_running_node_restores_into_a_stopped_one`) a `musubi-store-sqlite/tests/storage.rs` (`hot_backup_restores_the_snapshot`).

Po obnově nastane jeden ze dvou případů:

- **Log chybí.** To je výchozí stav: log je v `<data>/accept-log/` a obnova jde do prázdného adresáře.
- **Log existuje a je napřed.** Log leží na jiném disku (`accept_log_dir`, R13) nebo ho provozovatel ponechal. Obsahuje záznamy nad `meta.applied` obnovených outboxů i záznamy tenantů, kteří v záloze nejsou, a pod hlavou může mít segmenty už smazané.

**Značka obnovy:**

- **Záloha** zapíše do své kopie `control.db` klíč `meta.backup_log_head` = poslední potvrzená pozice logu, přečtená před kopírováním tenantů.
- **Obnova** spočítá značku `R`:
  - když log existuje, je `R` poslední potvrzená pozice logu (stejná obnova jako při startu, jen ke čtení; když by zastavila start, zastaví i `restore`, se stejnou chybou). `restore` pak nevyžaduje prázdný `accept_log_dir`;
  - když log chybí, je `R` = max(`backup_log_head`, `meta.applied` všech obnovených outboxů) + 2⁴⁰ a `restore` založí prázdný log, jehož první segment začíná pozicí `R` + 1. Mezera 2⁴⁰ pokrývá pozice, které uzel potvrdil po záloze a obnova je nezná. `shortcut:` při víc než 2⁴⁰ přijetích mezi zálohou a obnovou by se pozice mohla zopakovat (při 10 000 přijetích za sekundu za 3,5 roku). Kdyby to nestačilo, nahradí mezeru epocha obnovy v horních bitech pozice.
  - `R` zapíše do `control.db` jako `meta.restored_at_pos` (značka uzlu) a do každého obnoveného `outbox.db` jako `meta.restored_at_pos` = `R` a zároveň `meta.applied` = `meta.durable` = `R`. Zapisuje do kopie `.restore.new` před přejmenováním, se `fsync` jako dnes. `meta.durable` = `R` platí, protože `restore` soubory synchronizuje. Invariant `meta.projected` ≤ `meta.applied` zůstává, protože `meta.projected` obnoveného `main.db` je nejvýš původní `meta.applied`.
- **Záznamy logu nad obnovenou pozicí outboxu se zahodí, znovu se neaplikují.** Záznamy s pozicí ≤ `R` se obnoveným tenantům nepřehrají a obnova logu je nekontroluje proti control plane, protože tenant založený po záloze v obnoveném `control.db` není. Důvody:
  1. Obnova vrací tenanta k bodu zálohy včetně `main.db`. Mutace přijatá po záloze prošla kontrolou výchozí revize proti stavu, který obnova zahodila. Její promítnutí nad starší `main.db` by dalo stav, který nikdy neexistoval.
  2. Pod hlavou mohou chybět segmenty (rotace se řídila `meta.durable` outboxů před obnovou), takže souvislý replay od obnovené pozice nemusí jít.
  3. `Sent` a `Outcome` z té doby patří k doručením, která obnovený outbox nezná.

  Záznamy nad `R` jsou přijetí po obnově a přehrávají se normálně.
- **Okno deduplikace:** klíče idempotence žijí v `outbox.db`, takže obnova vrátí k bodu zálohy i okno. Klíč mutace přijaté po záloze obnova nezná. Opakovaný požadavek s ním je nová mutace s pozicí nad `R`. API to dokumentuje: okno deduplikace obnovu ze zálohy nepřežije.
- **Potvrzení, která klienti už dostali:** mutace s pozicí mezi `meta.applied` zálohy (výlučně) a `R` (včetně) jsou ztracené, i když je klient má potvrzené.
  - `GET /v1/mutations/{id}` pro takovou pozici vrátí `410 lost_in_restore` (pozice ≤ `meta.restored_at_pos` a mutace v outboxu chybí). Nikdy nevrátí `404` ani jinou mutaci, protože pozice do `R` se znovu nepoužijí.
  - `?after=<position>` s pozicí ≤ `R` je splněné hned: pozice je buď v obnoveném stavu, nebo ztracená.
  - Výchozí revize z doby po záloze je vyšší než obnovená, takže zápis nad ní vrátí `409 stale_revision` s aktuální revizí.
  - Ztracená mutace, která stihla odejít k poskytovateli, se vrátí v deltě jako příchozí změna. Po `410` má aplikace číst, ne slepě opakovat (dokumentace API).
- Doručení `sent` bez výsledku v obnoveném outboxu se po startu řeší jako `uncertain` (`locate`, kapitola 5.3), stejně jako po pádu.

**Testy:**

- `acceptlog_restore` (K0, `musubi-store-sqlite`): log s přijetími tenantů A a B a se smazaným nejstarším segmentem, outbox A vrácený na starší stav. Bez značky start zastaví. Se značkou start projde, záznamy ≤ `R` se nepřehrají a přijetí po obnově dostane pozici > `R`. Varianta bez logu: první pozice je `R` + 1.
- `restore_older_backup` (K9, `musubi-syncd/tests/backup.rs` vedle `backup_during_sync_…`): záloha, potom přijaté a potvrzené mutace, z nichž některé odešly falešnému Googlu, a obnova zálohy do prázdného adresáře. Varianta: log v `accept_log_dir` mimo datový adresář zůstane. Uzel nastartuje, `GET /v1/mutations/{id}` ztracených mutací vrátí `410 lost_in_restore`, opakovaný požadavek se starým klíčem vytvoří novou mutaci s pozicí > `R`, žádná pozice se nezopakuje a doručené objekty se vrátí deltou jako příchozí změny.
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
                         doručovací pracovník: Sent přes log ──► adaptér ──► Outcome přes log
```

- **Kontrola výchozí revize** (kapitola 3.5 návrhu, bod 2) musí zahrnout i nepromítnuté mutace. Tenant má krátký zámek přijetí: v něm přečte `rev` entity z `main.db`, porovná s posledním přijatým stavem entity v překryvu, zařadí záznam do zapisovače logu (tím je v překryvu jako „rezervovaný") a zámek pustí. Na `fdatasync` se pod zámkem **nečeká**, takže group commit přes tenanty zůstává. Dvě přijetí téže entity se stejnou výchozí revizí tak nemůžou projít obě.
- **Id mutace = pozice v logu.** Je globální, rostoucí a nikdy se znovu nepoužije, ani po rotaci (podmínka 4 v kapitole 4.3 návrhu). `outbox.db` ji ukládá jako primární klíč `mutations.pos`.
- **Vytvoření:** id umístění se odvodí deterministicky z (tenant, pozice mutace, cílová kolekce) jako 128bitová hodnota. Vzdálené id z něj: Google událost = base32hex id umístění (26 znaků, `ClientIdRule` Googlu), DAV = `<kolekce>/<id umístění>.ics|.vcf`. Doručení vytvoření s rezervovaným vzdáleným klíčem je už v záznamu `Accept`, takže přežije výpadek s logem.
- **Prozatímní položka:** `placements.item` je dnes `NOT NULL UNIQUE`. Promítnutí vytvoření založí položku s rezervovaným klíčem, prázdným validátorem a naším zakódovaným tělem jako surovou vrstvou (`items.provisional = 1`, `MAIN_V4`). Ozvěna z delty pak najde položku podle `(collection, key)` a jen ji doplní; žádné párování navíc.
- **`Sent` a `Outcome` jdou přes accept log** (stejně jako ve spiku: příkazy `Sent` a `Result`), ne přes samostatný `synchronous=FULL` zápis do `outbox.db`. Tím mají stejnou trvanlivost jako přijetí a sdílejí group commit.
- **Doručení odvozená z promítnutí** (krok 1) ve fázi 3 nevznikají: bez pravidel (fáze 5) a bez více umístění (fáze 4) má každá mutace nejvýš jedno umístění, známé už při přijetí. Krok 1 se implementuje (insert-or-ignore podle `(mutace, umístění)`, přednost existujících doručení, rušení čekajících mimo nový výpočet), aby byl tvar replaye hotový a testovaný, ale ve fázi 3 jen přepočítá to, co už v outboxu je. **Pozor pro fázi 5:** odvozená doručení zapsaná se `synchronous=NORMAL` by se při výpadku napájení mohla ztratit, zatímco vodoznak v `main.db` přežije. Fáze 5 je musí poslat přes log nebo bariérou trvanlivosti (riziko R10).

### 4.2 Schéma

`OUTBOX_V1` (nový soubor, vlastní WAL, `synchronous=NORMAL`, zapisuje jen zapisovatel outboxu):

```sql
CREATE TABLE meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);   -- schema, applied, durable, restored_at_pos
CREATE TABLE mutations(
  pos INTEGER PRIMARY KEY,            -- pozice v logu, nikdy znovu
  entity BLOB NOT NULL, kind TEXT NOT NULL, op TEXT NOT NULL, base_rev INTEGER,
  patch BLOB NOT NULL,                -- kanonická záplata (CBOR nebo JSON, rozhodne K1)
  idem_key TEXT NOT NULL, request_hash BLOB NOT NULL, accepted_at INTEGER NOT NULL);
CREATE UNIQUE INDEX mutations_idem ON mutations(idem_key);
CREATE TABLE deliveries(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  mutation INTEGER NOT NULL, placement BLOB NOT NULL, remote_key TEXT,
  state TEXT NOT NULL,                -- pending | sent | synced | conflict | failed | uncertain | cancelled
  attempts INTEGER NOT NULL DEFAULT 0, sent_at INTEGER, outcome BLOB,
  UNIQUE(mutation, placement));
CREATE INDEX deliveries_due ON deliveries(state, placement) WHERE state IN ('pending','sent','uncertain');
```

`MAIN_V4` (migrace `MAIN_V3` → `MAIN_V4` s daty, test jako u `MAIN_V3` ve fázi 2, `main_v3_migration_redecodes_tasks_once_offline` v `musubi-engine/tests/cases/k12.rs`): `meta.projected` (v `MAIN_V1` jen rezervovaný) začne žít; `items.provisional`; `placements.delivered_hash` (hash kanonického průmětu, který poskytovatel naposledy potvrdil; základ pro třícestné sloučení); tabulka `conflicts(id, entity, placement, field, ours, theirs, base, at, resolved)`. Přesné sloupce zafixuje K1 proti `crates/musubi-store-sqlite/src/schema.rs`.

### 4.3 Operace úložiště

Šest operací z plánu fáze 1 (kapitola 3.3) se upřesní na tvar s logem. Do `TenantStore` (rozhraní uvnitř workspace, mimo kontrakt adaptéru) přibude:

| Operace | Soubor | Kdo volá |
| --- | --- | --- |
| `AcceptLog::submit(tenant, cmd) -> Ticket` (rezervace pozice) a `Ticket::wait() -> Pos` (po `fdatasync`, který dávku pokryl) | log | API (přijetí), doručovací pracovník (`Sent`, `Outcome`) |
| `apply_log(&[(Pos, Cmd)])` | `outbox.db` | jen aplikátor; posune `meta.applied` |
| `durability_barrier() -> Pos` | `outbox.db` | rotace logu |
| `unprojected(after, limit)` | `outbox.db` (čtení) | zapisovatel tenanta |
| `insert_deliveries(&[DeliveryWrite])` | `outbox.db` | promítnutí krok 1, přes zapisovatele outboxu; insert-or-ignore |
| `project(&ProjectionWrite)` | `main.db` | zapisovatel tenanta; revize, žurnál, umístění, `meta.projected` v jedné transakci |
| `due_deliveries(limit)` | `outbox.db` (čtení) | doručovací pracovník; jen mutace pod `meta.projected` |
| `idem_lookup(key)` | `outbox.db` (čtení) | zapisovač logu |
| `mark_restored(dir, r)` | kopie `outbox.db` při obnově | `musubi-syncd restore` (kapitola 3.5) |

### 4.4 Čtení vlastních zápisů z fronty aplikátoru

Potvrzení předchází řádku v `outbox.db` i v `main.db` (kapitola 3.5 návrhu, bod 3). Fáze 3 to řeší **překryvem** v paměti tenanta:

- Překryv drží pro každou entitu seznam přijatých a nepromítnutých mutací (pozice, záplata, výsledná revize). Plní ho zapisovač logu po `fdatasync` dávky, vyprazdňuje zapisovatel tenanta po commitu `project` s `meta.projected` ≥ pozice. Po restartu je prázdný: replay běží dřív, než API obslouží první požadavek.
- `POST /v1/mutations` vrací `position` (neprůhledný řetězec) a `entity`.
- `GET /v1/entities/{id}` a `GET /v1/mutations/{id}` vrátí promítnutý stav s aplikovanými mutacemi z překryvu (stejná funkce `merge::apply_patch` jako promítnutí, takže výsledek je bajtově stejný jako po promítnutí) a stav doručení `pending`.
- `range`, `changes` a výpisy překryv nečtou (index výskytů nové události neexistuje, dokud se nepromítne). Přijmou `?after=<position>` a počkají, až `meta.projected` pozici dožene, nejvýš 2 s; pak vrátí `503 projection_lagging` s `Retry-After`. Výchozí čekání 2 s rozhodl vlastník 29. 11. 2026. Pozice ≤ `meta.restored_at_pos` je splněná hned (kapitola 3.5).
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
| `Applied { object }` | uloží surový stav a validátor z odpovědi (u DAV bez těla v odpovědi jedno `GET`, protože iCloud tělo po `PUT` přepisuje, live-k13.md 4.1); `delivered_hash` = průmět; ozvěna v deltě má shodný validátor a je no-op |
| `Conflict { current }` | (`412`; People `400 failedPrecondition`) načte aktuální stav (`current`, jinak `fetch`), zpracuje ho jako příchozí změnu (kapitola 12.4 návrhu) a doručení přepočítá. Třícestně po polích: základ = průmět s `delivered_hash`, vzdálená změna = `lift` aktuálního stavu, naše = entita. Nepřekrývající se pole se sloučí a zápis se zopakuje; u překrývajících vyhrává příchozí změna a do `conflicts` se zapíše poražená hodnota. Nejvýš 3 kola, pak `conflict` s důvodem |
| `Rejected { reason }` | trvalá chyba; jediné umístění → mutace se vrátí (entita se v `main.db` vrátí na revizi před mutací kompenzační projekcí se záznamem v žurnálu), stav `failed` |
| `Uncertain` nebo `sent` po restartu | `locate`, ne nové odeslání (kapitola 5.3) |
| `SyncError::RateLimited`/`Transient` před odesláním | opakování s back-offem; `Sent` se nezapisuje znovu |
| `SyncError::MissingScope` | účet bez zápisových scope (připojený před #47): doručení `failed` s `missing_scope`, účet hlásí `missing`, opětovný souhlas doručení obnoví |

Ochrana proti smyčce u jednoho umístění: ozvěna vlastního zápisu se pozná podle validátoru; když poskytovatel validátor v deltě změní bez změny obsahu (iCloud po `PUT`), `lift` dá prázdnou záplatu a nic se nedoručuje.

### 5.3 Nejistý výsledek po druzích a poskytovatelích

| Poskytovatel a druh | Vytvoření | Úprava, smazání |
| --- | --- | --- |
| Google Calendar | `locate` = `events.get` podle id odvozeného z umístění; existuje-li, **porovnat obsah** s odeslaným (O4: kolize nemusí být odhalena); shoda → `Applied`, neshoda → `failed` `remote_id_collision`, nic → znovu poslat (id je stejné, takže druhé vytvoření je bezpečné) | `get`; validátor a průmět rozhodnou mezi „prošlo" a „neprošlo"; neprošlo → nové podmíněné odeslání |
| Google Tasks | klientské id server ignoruje (T10). `locate` = `tasks.list` s `updatedMin` = `sent_at` − 1 min v cílovém seznamu a shoda obsahu (název, poznámky, termín, stav). Právě jedna shoda → `Applied`; žádná → znovu poslat; dvě a víc → `uncertain` pro aplikaci se seznamem kandidátů; engine nikdy sám nevybere (rozhodnuto 29. 11. 2026). Aplikace rozhodne přes `POST /v1/mutations/{id}/resolve` (`adopt` kandidáta, nebo `resend` s rizikem duplicity; K9) | jako Calendar; podmíněnost zápisu Tasks je **(neověřeno)**, T13 |
| Google People | značka v `clientData` (klíč `musubi.placement`, hodnota id umístění; O8). `locate` = výpis spojení s polem `clientData` od `sent_at`, shoda značky. Zpoždění propsání zápisu do výpisu („několik minut", O8; T10 naměřila 0,1–0,2 s v deltě) → `locate` bez nálezu se opakuje do 10 min, teprve pak „nic" | etag v `updateContact`; `get` a porovnání |
| CalDAV, CardDAV (generic) | `locate` = `GET` deterministické URL; tělo porovnat s odeslaným (UID a průmět, ne bajty, protože server může tělo přepsat) | `GET`, porovnání validátoru a průmětu |
| iCloud | jako generic. **Hvězdičkové podmínky profil `icloud` neposílá** (`If-None-Match: *` přepíše existující, `If-Match: *` vytvoří chybějící; live-k13.md 4.2). Ochranu proti přepsání dává jen nové jméno (id umístění); před opakovaným vytvořením po nejistotě vždy `GET` | `If-Match` s etagem funguje (`204`/`412`) u CalDAV; u CardDAV **(neověřeno)**, `403` z vdirsyncer #1145 (I1), T14 |

Profil zápisu je data v `musubi-dav::profile` (`star_preconditions: bool`, `carddav_if_match: Verified | Forbidden | Unknown`), ne větev kódu a ne kontrakt.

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

API odmítne **před přijetím** typovanou chybou mutaci, kterou jediné umístění neunese (`unsupported_field` se seznamem polí; u Tasks třeba čas termínu, opakování a připomenutí, kapitola 2.6 návrhu). Tichá ztráta pole není dovolená.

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
| `Located { Found(RemoteObject), Absent, Ambiguous(Vec<RemoteRef>) }` | `write.rs` | nový výčet, `#[non_exhaustive]`. `Option<RemoteObject>` by nejednoznačnou shodu Tasks (kapitola 5.3) neunesl |
| `WriteRequest` (cíl: `RemoteRef` nebo kolekce + klientský klíč, operace `Create | Update | Delete`, základ `Option<Raw>` + `Validator`, tělo `RawWrite`, `sent_at`) | `write.rs` | nový typ, `#[non_exhaustive]` s konstruktorem. Jméno ne `Delivery`, protože `placement::Delivery` už existuje |
| `ApplyOutcome { Applied, Conflict, Rejected, Uncertain }` | `write.rs` | nový výčet, `#[non_exhaustive]` |
| `trait KindWrite: Kind { type Patch: … }` a záplaty `EventPatch`, `TaskPatch`, `ContactPatch` | `write.rs` | nový trait; `Kind` se nemění (přidaný asociovaný typ bez výchozí hodnoty by byl změnou existujícího traitu) |
| `trait CodecWrite<K: KindWrite>: Codec<K> { fn encode(…); fn project(…); fn lift(…); }` | `write.rs` | nový trait (plán fáze 2, 3.8: `Codec` se nerozšiřuje) |
| `RemoteCollection::scheduling: Option<SchedulingMode>` (CalDAV kolekce s plánováním na serveru) | `provider.rs` | nové pole se serde default u struktury s `#[non_exhaustive]` (stejný vzor jako `delta` a `push`) |
| `ProviderDescriptor::scheduling` (`mode`, `invite_suppression`, `organizer_writes_reply`) | data v adaptérech | beze změny kontraktu; struktura je ve v0 |
| `KindCapabilities::write = true` u zapisovatelných druhů, `conditional_update`/`conditional_delete`/`client_id` podle T13 a T14 | data v adaptérech | beze změny kontraktu |

Test zmrazení:

- `crates/musubi-testkit/tests/contract_freeze.rs`: do `MODULES` přibude `crates/musubi-model/src/write.rs`; `docs/contract/v0.md` dostane v kapitole 5 nový hash `provider.rs` a řádek `write.rs` (`capability.rs` jen tehdy, když se jeho kód změní; hash je SHA-256 normalizovaného textu bez komentářů a prázdných řádků do `#[cfg(test)]`, takže samotná dokumentace se nepočítá), v kapitole 6 záznam „v0.1 (fáze 3): zápisy, důvod, seznam položek", v kapitole 2 odstavec „kontrakt slovy" pro zápis a v kapitole 3 ověření zápisů (K10, K11).
- Nový test `crates/musubi-testkit/tests/contract_additive.rs`: drží doslovnou kopii minimálního `impl Provider` a `impl Codec<Event>` (`musubi_model::kind::Event`) tak, jak se psala proti v0 (bez `writer`, bez `CodecWrite`), a musí se přeložit. Tím je aditivita dokázaná překladačem, ne jen tvrzená.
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
| `write_conflict_same_field` | příchozí vyhrává, záznam v `conflicts` | ✔ | ✔ | ✔ |
| `write_uncertain_create` | „timeout po commitu" → `locate` → `synced`, jeden objekt | ✔ | ✔ | — (chybu nejde vyvolat) |
| `write_uncertain_update` | totéž pro úpravu | ✔ | ✔ | — |
| `write_uncertain_tasks_ambiguous` | dvě shodné kopie → `uncertain`, nic se neposílá | ✔ (Tasks) | — | — |
| `write_collision` | Google id existuje s jiným obsahem → `failed remote_id_collision` | ✔ | — | — |
| `write_icloud_stars` | profil `icloud` nepošle `If-None-Match: *` ani `If-Match: *` | — | ✔ (`icloud`) | — |
| `write_rejected` | `400`/`403` → `failed`, mutace vrácena kompenzační projekcí | ✔ | ✔ | ✔ |
| `write_coalesce` | 20 mutací téže entity během pomalého zápisu → nejvýš 2 zápisy | ✔ | ✔ | ✔ |
| `write_idempotency` | stejný klíč 2× → jedna mutace; jiný hash → `422` | ✔ | ✔ | ✔ |
| `rsvp_*`, `organizer_*` | kapitola 5.5 | ✔ | ✔ | ✔ (bez rozesílání) |
| `write_missing_scope` | účet bez zápisových scope → `failed missing_scope` | ✔ | — | — |

Falešné servery dostanou chyby: `TimeoutAfterCommit` (zápis provede, spojení zavře bez odpovědi), `StaleValidator` (vynutí `412`), `Rewrite` (iCloud: změní tělo a etag po `PUT`), `PreconditionFailed400` (People), `IgnoreClientId` (Tasks), `Latency(ms, jitter)` pro Z2. Každá chyba má test tvaru odpovědi jako dnešní `google_server.rs` a `dav_server.rs`.

## 9. Test výpadku napájení

`kill -9` ani `abort()` nezahodí page cache (storage.md, „Co test neověřuje"). Fáze 3 proto přidá skutečný test ztráty nesynchronizovaných dat. Oba nástroje potřebují root nebo VM; lokálně u vlastníka `sudo` vyžaduje heslo.

| Varianta | Kde a kdy | Co dělá |
| --- | --- | --- |
| **LazyFS** (FUSE, připnutý commit, build ze zdrojů) | job `powerloss` v nightly a `workflow_dispatch` na `ubuntu-24.04` (hostované runnery mají `sudo` bez hesla); zda runner dovolí FUSE mount, je **(neověřeno)** a K2 to ověří jako první krok | `musubi-testkit` binárka `powerloss` pustí zátěž přijetí (16 tenantů, `Accept` + `Sent` + `Outcome`, s rotací) na mountu LazyFS, v náhodném bodě pošle `lazyfs::clear-cache` (zahodí vše bez `fsync`) a zabije proces; restart, ověření; 200 kol v nightly |
| **`dm-log-writes`** + `replay-log` (jako xfstests generic/482) | skript `scripts/powerloss/dm-log-writes.sh` ve VM (`virtme-ng` nebo libvirt), spouští **koordinátor ručně**: při přijetí K2, po každé změně `acceptlog` a před K11; na ext4 i XFS | zaznamená všechny zápisy na loop zařízení, přehraje stav ke každé značce flush/FUA, připojí a ověří; pokryje každý bod, kde mohl proud vypadnout |

Ověření po každém kole (stejné pro obě varianty):

- každé potvrzené přijetí (klient si zapsal pozici po odpovědi) je v logu nebo v `outbox.db` a promítne se; žádné zdvojené (klíč idempotence nejvýš jednou);
- start buď projde, nebo selže jen v případech „zastavení" z tabulky v kapitole 3.2. Ty se při výpadku napájení **nesmí** objevit, protože patří jen k poškození médiem; jejich výskyt je chyba;
- pro každý stav: který řádek tabulky z kapitoly 3.2 nastal (počet podle řádků do zprávy). Zvlášť se ověří: poslední potvrzená dávka bez `C` zůstane, utržené `C(N)` na začátku posledního zápisu dávku N neodstraní a potvrzená dávka se nikdy neodřízne. Kdyby se některý z těchto bodů nepotvrdil, platí náhradní návrh se dvěma `fdatasync` z kapitoly 3.2 a rozhodne vlastník;
- obnova ze zálohy po výpadku (kapitola 3.5): po úspěšném `restore` se značka `meta.restored_at_pos` najít musí, a když `restore` nedoběhl, nesmí zbýt částečně zapsaná značka;
- `Sent` bez `Outcome` vede po restartu na `uncertain`, nikdy na nové odeslání (proti falešnému Googlu počítadlo vytvoření);
- `main.db` a `outbox.db` se `synchronous=NORMAL`: ztracené transakce dorovná replay; `meta.projected` nikdy není nad `meta.applied` po replayi.

Výsledek se zapíše do `docs/research/phase3/powerloss.md` s výslovným rozsahem: který nástroj, která FS, kolik stavů. **Rozhodnuto 29. 11. 2026:** když LazyFS na hostovaném runneru nepoběží, stačí ruční běh `dm-log-writes` ve VM s výsledkem zapsaným v `powerloss.md`. Nightly job se pak vypne a kritérium K2 stojí na ručním běhu. Vlastní runner s rootem je odložený (kapitola 11.2).

## 10. Kontrolní body

Fáze začíná accept logem (rozhodnutí vlastníka). K0 a K1 běží souběžně: formát logu nese tělo příkazu jako neprůhledné bajty a na kontraktu adaptéru nezávisí. T9, T13 a T14 spouští koordinátor, ne pracovník ani CI, a mohou běžet hned.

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

Závislosti, které diagram zjednodušuje: K7 testuje s `FakeProvider` (dostane `ProviderWrite`) a nečeká na K5 ani K6. K8 potřebuje K5, K6, K7 a T9. K9 potřebuje K3 a K7. K10 čeká na K2, K8 a K9.

### K0. Sdílený accept log

- **Cíl:** kapitola 3 v produkčním kódu.
- **Crates:** `musubi-store-sqlite` (`acceptlog.rs`, `schema.rs`: `CONTROL_V3`), `musubi-model` (`store.rs`: `AcceptLog`, `Pos`, `Cmd` jako neprůhledné bajty + tenant + druh), `musubi-syncd` (`admin.rs`: záloha a obnova se značkou).
- **Hotovo:**
  - formát z kapitoly 3.1: záznam o potvrzení dávky N v zápisu dávky N+1, jeden `fdatasync` na dávku, nečinné vyprázdnění po `commit_idle` a zapečetění segmentu při rotaci;
  - obnova z kapitoly 3.2. Každý řádek tabulky má vlastní test. Fixtures jsou dvanáct případů poškození ze spiku (`corruption_cases` v `acceptgc.rs`; nulový úsek delší než dávka na konci už start nezastaví, ale odřízne se, protože za ním není platný pozdější zápis) a nové případy: poškozená zapečetěná dávka, neshoda CRC dávky v `C`, poškození s platným záznamem pozdějšího zápisu za ním, poslední dávka bez `C`, utržené `C` na začátku posledního zápisu, nezapečetěný ne-poslední segment, díra mezi segmenty a staré bloky smazaného segmentu za koncem dat;
  - rotace a mazání segmentů s bariérou trvanlivosti (kapitola 3.3); `durability_barrier` zatím volá testovací aplikátor nad dočasným SQLite souborem, skutečný přijde v K3;
  - okno deduplikace přes množinu nezapsaných klíčů a `idem_lookup` (v K0 nad testovacím aplikátorem);
  - náhrobek tenanta (kapitola 3.4) v `control.db` (nová migrace `CONTROL_V3` za `CONTROL` a `CONTROL_V2`: `tenants.deleted_at`, s testem jako ve fázi 2);
  - **značka obnovy (kapitola 3.5) je povinná část K0:** `meta.backup_log_head` v záloze (`admin::backup_into`), výpočet `R`, `meta.restored_at_pos` v `control.db` a v outboxech a založení logu od `R` + 1 v `admin::restore`/`fill`, pravidlo „záznamy ≤ `R` se nekontrolují ani nepřehrávají" v obnově logu;
  - chyba `fdatasync` → uzel přestane přijímat (test s vloženou chybou přes `#[cfg(feature = "crash-points")]`).
- **Přijetí:**
  - `accept_crash`: `kill -9` a body pádu (před zápisem dávky, po `write` a před `fdatasync`, po `fdatasync` a před odpovědí, po odpovědi před nečinným vyprázdněním, uprostřed rotace po zapečetění a před založením nového segmentu, před a po `unlink`), 200 kol v PR, 1 000 v nightly; žádné ztracené ani zdvojené potvrzené přijetí;
  - `acceptlog_rotation`: požadavek s klíčem K přijatý v segmentu 1; rotace, bariéra, smazání segmentu 1; opakovaný požadavek s K dostane původní pozici a do logu se nic nezapíše; po 24 h (pevné hodiny) je K nová mutace;
  - `acceptlog_corruption`: tabulka případů z kapitoly 3.2. Každý buď odřízne (jen nepotvrzená data), nebo zastaví start s typovanou chybou;
  - `acceptlog_one_sync_per_batch`: pod souvislou zátěží (16 tenantů) je počet `fdatasync` roven počtu dávek plus nečinná vyprázdnění a zapečetění (počítadlo za `#[cfg(feature = "crash-points")]`); potvrzení dávky nikdy nečeká na záznam o potvrzení;
  - `acceptlog_restore` (kapitola 3.5);
  - benchmark Z1 a Z4 v malém měřítku běží v `bench-smoke` (jen měří, viz kapitola 12.2).
- **Závisí na:** nic. Je to start fáze.
- **Souběžně:** K1, T9, T13, T14.

### K1. Rozhraní v0.1 a kostra

- **Cíl:** zafixovat rozhraní, aby K3–K7 běžely souběžně.
- **Crates:** `musubi-model` (`write.rs`, `provider.rs`: `writer` a `RemoteCollection::scheduling`, `capability.rs` beze změny, `store.rs`: operace z kapitoly 4.3, `placement.rs` beze změny), `musubi-store-sqlite` (podpisy s `todo!("K3")`), `musubi-testkit` (`FakeProvider` implementuje `ProviderWrite`; `contract_freeze`, `contract_additive`), `docs/contract/v0.md`.
- **Hotovo:** kapitola 6 celá; `MAIN_V4` a `OUTBOX_V1` jako DDL s migračním testem (`MAIN_V3` s daty → `MAIN_V4`, soubor s verzí 5 vrací `SchemaTooNew` a zůstane bajtově stejný); rozhodnutí formátu záplaty v `mutations.patch` (CBOR nebo kanonický JSON; doporučení: kanonický JSON, je čitelný v exportu a už ho máme jako typ `CanonicalJson` v `musubi-model::store`); typy chyb API (`stale_revision`, `unsupported_field`, `idempotency_key_reused`, `no_scheduling_channel`, `projection_lagging`, `accept_backpressure`, `lost_in_restore`).
- **Přijetí:** CI zelené včetně `contract_freeze` s novým hashem a `contract_additive`; `FakeProvider` bez `todo!()`; Google a DAV adaptéry se přeloží beze změny (vrací `writer() = None`).
- **Závisí na:** nic.
- **Souběžně:** K0.

### K2. Test výpadku napájení

- **Cíl:** kapitola 9.
- **Crates:** `musubi-testkit` (binárka `powerloss`), `scripts/powerloss/`, `.github/workflows/ci.yml` (job `powerloss`).
- **Hotovo:** první krok ověří, zda hostovaný runner připojí FUSE (výsledek do `powerloss.md`); LazyFS připnutý na commit s hashem tarballu; skript `dm-log-writes.sh` s návodem pro VM; ověření z kapitoly 9.
- **Přijetí:** 200 kol LazyFS bez nálezu v nightly, **nebo** (když FUSE na runneru nejde; rozhodnutí 7 z 29. 11. 2026) ruční běh `dm-log-writes` koordinátorem ve VM na ext4 i XFS s každým stavem flush ověřeným. Zpráva `docs/research/phase3/powerloss.md` uvádí počty stavů po řádcích tabulky z kapitoly 3.2 a výslovně potvrzuje, že se potvrzená dávka neodřízla a start se po běžném výpadku nezastavil. Jinak platí náhradní návrh z kapitoly 3.2. Zpočátku jen nad accept logem a testovacím aplikátorem; po K3 se rozšíří na `outbox.db` a `main.db` a zopakuje před K11.
- **Závisí na:** K0 (rozšíření na K3).
- **Souběžně:** K1, K3–K9.

### K3. Outbox, promítnutí, replay a čtení vlastních zápisů

- **Cíl:** kapitola 4.
- **Crates:** `musubi-store-sqlite` (`outbox.rs`, `tenant.rs`: `project`, `unprojected`), `musubi-engine` (`project.rs`, `overlay.rs`, `merge.rs::apply_patch`).
- **Hotovo:** aplikátor (jediný zapisovatel outboxu, příkazy `Accept`, `Sent`, `Outcome`, `insert_deliveries`, bariéra); zámek přijetí tenanta a kontrola výchozí revize s překryvem; promítnutí krok 1 a 2; replay jako první při otevření tenanta (před stránkou příjmu); prozatímní položka; kompenzační projekce po `Rejected`; překryv se stropem; záloha `outbox.db` po `main.db` (test v `musubi-syncd/tests/backup.rs` už na pořadí čeká).
- **Přijetí:**
  - dvě souběžná přijetí téže entity se stejnou výchozí revizí: právě jedno projde, druhé `409 stale_revision`, i když první ještě není v `outbox.db`;
  - `read_your_writes`: aplikátor pozdržený bodem pádu; `GET /entities/{id}` hned po `202` vrátí změnu s `pending`; po uvolnění je výsledek bajtově stejný; `range?after=` počká na promítnutí, po 2 s `503 projection_lagging`;
  - replay: pád mezi krokem 1 a 2 promítnutí (bod pádu), pád po `apply_log` před `project`, pád po `project` před vyprázdněním překryvu; po restartu stejný stav `main.db` jako bez pádu;
  - doručení `sent` nebo s výsledkem dá umístění vždy; `pending` mimo nový výpočet se zruší před commitem vodoznaku (test s ručně připraveným outboxem, protože ve fázi 3 nový výpočet jinak nic neubírá);
  - `due_deliveries` nikdy nevrátí doručení mutace nad `meta.projected`;
  - `accept_crash` rozšířený o aplikátor a promítnutí.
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
  - People: `createContact` s `clientData` značkou, `updateContact` s etagem a `updatePersonFields`, `400 failedPrecondition` → `Conflict`, `deleteContact`; souběžnost 1 na účet;
  - `403` zápisu bez scope → `MissingScope`; `429` → `RateLimited` bez zápisu `Sent` navíc;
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
  - `507`, `503` a `Retry-After` u zápisu → `RateLimited`/`Transient`.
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
  - režie jádra na doručení (Z7) v malém.
- **Závisí na:** K1, K3.
- **Souběžně:** K4, K5, K6. Dva pracovníci: doručování a nejistota (`deliver.rs`) a sloučení (`merge.rs`).

### K8. RSVP a změny organizátora

- **Cíl:** kapitola 5.5.
- **Crates:** `musubi-engine`, `musubi-google`, `musubi-dav`, `musubi-ical` (záplata `PARTSTAT`).
- **Přijetí:** scénáře `rsvp_*` a `organizer_*` (kapitola 8); `no_scheduling_channel` před přijetím u kolekce bez plánování s účastníky; Google nikdy `sendUpdates=none` u události s účastníky (test na falešném serveru čte parametr); kanál účastníka v odpovědi API; chování podle výsledků T9 zapsané do kapitoly 14.6 návrhu.
- **Závisí na:** K5, K6, K7, T9.

### K9. Server

- **Cíl:** spojit vše v `musubi-syncd`.
- **Crates:** `musubi-syncd` (`write.rs`, `read.rs`).
- **Hotovo:**
  - `POST /v1/mutations` s povinnou hlavičkou `Idempotency-Key`, tělo: entita (nebo kolekce u vytvoření), druh mutace, `base_rev`, záplata; odpověď `202` s `mutation`, `position`, `entity`; `?wait=primary|all&timeout_ms=` (nejvýš 30 s) vrátí výsledek doručení, nebo `202` po vypršení;
  - `GET /v1/mutations/{id}` (stav po umístěních; `410 lost_in_restore` pro pozici ztracenou obnovou, kapitola 3.5);
  - `POST /v1/mutations/{id}/resolve` pro doručení `uncertain` s kandidáty (Tasks, kapitola 5.3): `adopt` = spárovat s vybranou kopií, `resend` = poslat znovu s rizikem duplicity. Jiné doručení než `uncertain` vrátí `409`;
  - stav doručení u umístění a souhrn u entity v `GET /v1/entities` a v proudu změn (záznam žurnálu `ChangeTarget` placement, už v modelu);
  - `GET /v1/conflicts?entity=…` a `POST /v1/conflicts/{id}/resolve` (vrátit poraženou hodnotu = nová mutace);
  - `?after=<position>` u `range`, `changes` a výpisů (kapitola 4.4);
  - přijetí jen po skončení replaye tenanta (do té doby `503`).
- **Přijetí:**
  - e2e: vytvoření události proti falešnému Googlu, Radicale a falešnému iCloudu, `wait=primary` vrátí `synced`; změna v proudu změn se stavem `pending` a pak `synced`;
  - `Idempotency-Key` chybí → `400`; stejný klíč, jiné tělo → `422`;
  - `409 stale_revision` s aktuální revizí v těle;
  - zápis do kolekce účtu bez zápisových scope → mutace `failed missing_scope` a účet `missing`;
  - API klíč tenanta A nezapíše do entity tenanta B (test autorizace);
  - heslo DAV a tokeny se neobjeví v odpovědi ani v logu na úrovni `trace` (test fáze 2 rozšířený o zápisovou cestu).
- **Závisí na:** K3, K7.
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
- **Kroky:** vytvoření, úprava a smazání pro každý druh; konflikt vyvolaný změnou v UI poskytovatele mezi přijetím a doručením (pozdržené doručení přes ladicí přepínač); nejisté vytvoření vyvolané odpojením sítě po odeslání (`iptables` na loopback proxy, nebo proxy, která zahodí odpověď); RSVP a změna času organizátorem; měření „zápis potvrzený poskytovatelem" (medián a p95 z aspoň 50 zápisů na poskytovatele).
- **Výstup:** `docs/research/phase3/live-k11.md`; odchylky jako nové úkoly. Odchylka, která mění kontrakt, se opraví před K12.
- **Závisí na:** K10.

### K12. Kontrakt v0.1

- **Cíl:** kapitola 6.
- **Hotovo:** `docs/contract/v0.md` kapitoly 2, 3, 5 a 6 doplněné o zápisy a výsledky K10 a K11; seznam živě neověřeného (pravděpodobně Tasks `If-Match`, iCloud RSVP); `contract_freeze` a `contract_additive` zelené. Pokud K11 vynutila lámající změnu, vznikne místo toho `docs/contract/v1.md` podle pravidel v0.
- **Přijetí:** K10 a K11 prošly; CI zelené.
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
- Vlastní runner s rootem pro automatický test výpadku napájení v nightly (odloženo, rozhodnutí 7).
- PostgreSQL.

## 12. CI, benchmarky, rizika, rozhodnutí

### 12.1 CI

| Job | Změna |
| --- | --- |
| fmt, clippy, deny | beze změny |
| test | `acceptlog_*`, `accept_crash` (200 kol), `read_your_writes`, migrace `MAIN_V4`/`OUTBOX_V1`/`CONTROL_V3`, `acceptlog_restore`, `acceptlog_one_sync_per_batch`, `contract_freeze` s `write.rs`, `contract_additive` |
| conformance | zápisové scénáře z kapitoly 8 proti falešnému Googlu, falešnému DAV a Radicale |
| bench-smoke | Z1, Z2, Z4, Z7 v malém měřítku; B3, B3t a D2 dál |
| nightly | `accept_crash` 1 000 kol, `crash_write` 1 000 kol, `crash_replay`, plné Z1–Z8 |
| powerloss (nový) | nightly a `workflow_dispatch`; LazyFS, 200 kol (kapitola 9); podmíněný výsledkem K2 |

### 12.2 Benchmarky

Čísla z jednoho stroje a z jednoho běhu se uvádějí s HW a FS (jako fáze 1 a 2). Spike měřil na btrfs nodatacow a spotřebitelském NVMe bez PLP.

| Benchmark | Co měří | Rozpočet |
| --- | --- | --- |
| Z1 | latence přijetí v produkčním kódu: 1 a 16 tenantů, se `Sent` a `Outcome`, a během importu téhož tenanta; p50, p99, p99,9, příkazů na `fdatasync` | **jen měří a hlásí** (rozhodnutí vlastníka); kritérium vydání 1.0: s PLP p99 pod 10 ms, během importu pod 20 ms. Hrubá regrese proti spiku (16 tenantů p99 10,6–13,4 ms) nad 2× na stejném stroji je chyba k prošetření, ne brána |
| Z2 | zápis potvrzený poskytovatelem: od `POST` po `synced`, falešný Google a falešný DAV s odezvou 150 ms ± 50 ms na požadavek **(neověřeno, jaká odezva je realistická; K11 ji změří)** | **p95 pod 1 s, medián pod 400 ms** (brána fáze 3, kapitola 11.1 a 5.1 návrhu) |
| Z3 | viditelnost: od `202` po promítnutí (`meta.projected` ≥ pozice), v klidu a během importu | v klidu měří se (kapitola 5.1: „typicky hned"); během importu **(neměřeno)**, zveřejní se rozdělení |
| Z4 | cena záznamu o potvrzení: Z1 se záznamem v zápisu další dávky a bez něj (ladicí přepínač); `fdatasync` na dávku pod souvislou zátěží; řídký provoz (příchod po 1–20 ms), kde požadavek může čekat na `fdatasync` nečinného vyprázdnění; podle toho se nastaví `commit_idle` | pod zátěží jeden `fdatasync` na dávku (hlídá test `acceptlog_one_sync_per_batch`); přírůstek p99 v souvislé zátěži nejvýš 0,5 ms **(neověřeno)**, řídký provoz se měří a hlásí |
| Z5 | rotace: p99 přijetí během rotace, bariéry a mazání segmentu proti běhu bez rotace; cena `idem_lookup` | přírůstek p99 nejvýš 2 ms **(neověřeno)** |
| Z6 | replay při otevření tenanta s 10 000 nepromítnutými mutacemi a obnova logu se 64 MiB segmentem | otevření tenanta pod 2 s, obnova uzlu pod 5 s **(neověřeno)** |
| Z7 | režie jádra na doručení bez času u poskytovatele (falešný server s nulovou odezvou) | p99 pod 20 ms (kapitola 5.1: vlastní režie pod 20 ms) |
| Z8 | konflikt: `412` → načtení → sloučení → zopakování | měří se; očekávají se tři požadavky a režie jádra jako Z7 |

Měří binárka `crates/musubi-testkit/src/bin/bench.rs` (nové podpříkazy `z1`…`z8`) nad `musubi-syncd` jako procesem; Z1, Z4 a Z5 i přímo nad `acceptlog` bez HTTP, aby šla čísla porovnat se spikem.

### 12.3 Rizika

| # | Riziko | Zmírnění |
| --- | --- | --- |
| R1 | Záznam o potvrzení dávky N leží v zápisu dávky N+1 (rozhodnutí 8). Poslední potvrzená dávka bez `C` se pozná jen podle CRC záznamů a hranic dávky, takže její poškození médiem před dalším zápisem obnova odřízne jako utržený konec. Mezi souvislou zátěží a nečinností může požadavek počkat na `fdatasync` nečinného vyprázdnění | pravidla obnovy z kapitoly 3.2 s důkazem pozdějším zápisem (`w`); okno je jen `commit_idle` a jeden `fdatasync`; K2 ověří každý řádek tabulky při výpadku; Z4 měří řídký provoz. Když K2 najde nesoulad, nastoupí náhradní návrh se dvěma `fdatasync` (samostatný `.commit`, potvrzení až po něm) a schválí ho vlastník |
| R2 | LazyFS nepoběží na hostovaném runneru (FUSE) | rozhodnuto: stačí ruční `dm-log-writes` ve VM, který spouští koordinátor při K2, K10 a po každé změně `acceptlog`, s výsledkem v `powerloss.md`; mezi běhy chybí automatická kontrola výpadku. Runner s rootem je odložený |
| R3 | Vrstva záplat tiše poškodí data (kódované hodnoty, výjimky) | odmítání `ENCODING`/`CHARSET`, re-parse uvnitř vrstvy, property test, fixtures z iCloudu |
| R4 | iCloud: prohozené hvězdičky, přepis těla, vzkříšení obsahu smazaného kalendáře | profil bez hvězdiček, jména z id umístění, `GET` před opakovaným vytvořením, základ vždy z těla po `PUT`; kolekce se nezakládají ani nemažou |
| R5 | iCloud CardDAV `If-Match` → `403` (I1) | T14; při potvrzení `GET` + porovnání těsně před `PUT` a `conditional_update: None` v popisu; zbytkové okno souběhu přiznané v `v0.md` |
| R6 | Google Tasks: bez klientského id a bez skrytého pole → nejisté vytvoření může skončit duplicitou nebo nejednoznačností | shoda obsahu v okně `updatedMin`; nejednoznačnost = `uncertain` pro aplikaci, engine nikdy nevybírá (rozhodnuto); aplikace rozhodne přes `resolve` |
| R7 | Google id kolize neodhalená (O4) | `locate` porovnává obsah; `remote_id_collision` |
| R8 | Živé testy pošlou pozvánku cizímu člověku | účastníci jen adresy uživatele; skript odmítne jinou doménu nebo adresu mimo seznam; objekty jen nově založené |
| R9 | Obnova ze starší zálohy (log napřed před outboxem nebo log chybí) nebo smazání tenanta zastaví start uzlu, nebo uzel znovu použije pozici, kterou klient už má | značka obnovy `meta.restored_at_pos` (kapitola 3.5, povinná v K0), záznamy ≤ `R` se zahodí, `410 lost_in_restore`; náhrobek tenanta v `control.db`; testy `acceptlog_restore` a `restore_older_backup`. Zbytek: mezera 2⁴⁰ pozic při obnově bez logu (`shortcut:` v kapitole 3.5) |
| R10 | Doručení odvozená z pravidel (fáze 5) se `synchronous=NORMAL` ztratí při výpadku, vodoznak přežije | ve fázi 3 nevznikají; fáze 5 je musí poslat přes log nebo bariérou; zapsáno do kapitoly 4.1 a do mimo rozsah |
| R11 | Chyba `fdatasync` a opakování po ní | uzel přestane přijímat a skončí; test s vloženou chybou |
| R12 | Import téhož tenanta drží zapisovatele tenanta, promítnutí zaostává, překryv roste | strop překryvu a `503 accept_backpressure`; Z3 během importu; `?after=` s limitem |
| R13 | Zastavení celého svazku během importu (btrfs, storage.md 4.5.2) zhorší přijetí i doručení | Z1 během importu; doporučení provozovateli: accept log na jiném disku (konfigurovatelná cesta `accept_log_dir`); mechanismus **(neověřeno)** |
| R14 | Účty připojené před #47 nemají zápisové scope | `MissingScope` → `failed missing_scope` a `missing` na účtu; opětovný souhlas |
| R15 | Rozsah fáze: zápis pro tři druhy u dvou rodin adaptérů a RSVP | pořadí K5/K6 souběžně po T13/T14; K8 až po T9; „tento a následující" a operace s kolekcemi mimo rozsah |

### 12.4 Otevřené otázky pro vlastníka

Žádné. Všechny otázky návrhu plánu vlastník rozhodl 29. 11. 2026 (kapitola 12.5). Nové otázky z K2 (náhradní návrh se dvěma `fdatasync`) nebo z T13, T14 a K11 (lámající změna kontraktu) přijdou sem.

### 12.5 Rozhodnuto (29. 11. 2026)

| # | Otázka | Rozhodnutí | Kde je zapracované |
| --- | --- | --- | --- |
| 1 | Jméno verze kontraktu | **v0.1**, aditivní. Test zmrazení dostane `write.rs`, test `contract_additive` zůstává. `v1.md` jen při lámající změně | kapitola 6, K1, K12 |
| 2 | Délka okna deduplikace | **24 h** | kapitola 3.3, K0 (`acceptlog_rotation`) |
| 3 | Google Tasks: nejisté vytvoření se dvěma shodnými kopiemi | **`uncertain` pro aplikaci**, engine nikdy nevybírá sám. Aplikace rozhodne přes `resolve` (`adopt`, `resend`) | kapitoly 5.3 a 6 (`Located::Ambiguous`), K5, K9, R6 |
| 4 | „Tento a následující" | **mimo fázi 3** | kapitoly 5.4 a 11 |
| 5 | CRC-32, nebo CRC-32C | **CRC-32 ze spiku**, žádná nová závislost | kapitola 2 |
| 6 | Výchozí čekání `?after=` | **2 s**, pak `503 projection_lagging` | kapitola 4.4 |
| 7 | Důkaz výpadku, když LazyFS na runneru nepoběží | stačí **ruční `dm-log-writes` ve VM** s výsledkem v `powerloss.md`; runner s rootem je odložený | kapitola 9, K2, R2, kapitola 11 |
| 8 | Cena záznamu o potvrzení | záznam o potvrzení dávky N se zapíše **s daty dávky N+1 pod jejich `fdatasync`**, na cestě potvrzení žádný druhý `fdatasync`. Nečinné vyprázdnění samostatným `C`. Potvrzení po `fdatasync`, který dávku udělá trvalou. Záznam slouží jen obnově. Poslední potvrzená dávka bez `C` se neodřízne, když je neporušená (CRC záznamů a hranice dávky). Pravidla zastavení a odříznutí ověří K2; při nesouladu náhradní návrh se dvěma `fdatasync` (R1) | kapitoly 3.1 a 3.2, K0, K2, Z4, R1 |
| 9 | Účty pro T9 | **akce vlastníka před K8:** druhý testovací účet Google a adresa mimo Google, kterou vlastník vlastní | K8, kapitola 11.1 (T9) |
| 10 | Obnova ze starší zálohy, log napřed před outboxem (nová položka) | **povinná značka obnovy v K0** (`meta.restored_at_pos`). Záznamy logu do značky se zahodí, ne znovu aplikují. Okno deduplikace obnovu nepřežije. Ztracená potvrzení vrátí `410 lost_in_restore`. Testy `acceptlog_restore` a `restore_older_backup` | kapitola 3.5, K0, K9, R9 |
