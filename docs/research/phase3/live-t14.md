# Fáze 3: živá kontrola zápisů iCloudu (T14)

Stav: hotovo kromě RSVP (vynecháno) · datum: 2026-11-29 · plán: [T14](../../plan/phase3.md#t14-živá-kontrola-zápisů-icloudu-spouští-koordinátor) · fixtures: [`crates/musubi-testkit/fixtures/dav/icloud-t14/`](../../../crates/musubi-testkit/fixtures/dav/icloud-t14/)

## 1. Otázka

Platí předpoklady K6 pro profil `icloud`? Konkrétně: funguje na CardDAV `If-Match` s aktuálním a zastaralým etagem (vdirsyncer #1145, I1: `403`?), jak se chová `DELETE` s `If-Match`, platí na CardDAV prohozené hvězdičky z K13b, vrací `PUT` tělo, nebo jen ETag, a jak iCloud přepíše tělo VEVENT po záplatě s výjimkou a EXDATE.

## 2. Metoda a omezení

- 2026-11-29, osobní Apple ID uživatele s heslem pro aplikace (jako T11, K10 a K13b). Uživatel povolil zápisy **jen do objektů, které skript založí**: kalendář `musubi-t14` (adresa `musubi-t14-<hex>/`) a kontakty se jménem souboru `musubi-t14-<UUID>.vcf`. Každou adresu skript zapsal do stavového souboru ještě před požadavkem a `DELETE` poslal jen na adresu, která byla ve stavu a začínala `musubi-t14-`. Existující kalendáře, události, adresář ani kontakty se neměnily.
- Skript v Pythonu (jen stdlib) mimo repozitář, přímo CalDAV/CardDAV, nejvýš 1 požadavek za sekundu, s ústupem při `429`/`503` podle `Retry-After`. Heslo četl ze souboru 0600, do logu ani na výstup se nedostalo.
- **Těla psal kodek Musubi**, ne skript: vytvoření i každá úprava šly přes `CodecWrite::encode` z vrstvy záplat K4 (větev `k4-patch`, PR #62, `c383bd0`), u úprav vždy nad tělem, které iCloud vrátil v posledním `GET`. Kontrola výsledku přes `Codec::decode` téhož crate.
- Události bez `ORGANIZER` a `ATTENDEE`, aby iCloud nic nerozesílal. RSVP (pozvaný mezi dvěma adresami uživatele) **vynecháno**: druhý účet zatím není.
- Fixtures: DSID → `DSID`, partition host → `pNN`, etagy → `"ETAGn"` (zástupné hodnoty platné v rámci jednoho souboru). Těla jsou naše vlastní testovací data. `summary.json` shrnuje všechny výsledky.
- 87 požadavků, žádný `429` ani `503`, žádný `Retry-After`. Chování iCloudu při omezení zápisu tedy zůstává neověřené.

## 3. CardDAV

### 3.1 Vlastní adresář

`MKCOL` s `resourcetype` `addressbook` v `carddavhome/`: **`403` s tělem `Invalid URI`**. iCloud má jen jeden adresář (`card/`), další založit nejde. Testovací kontakty proto šly do `card/`, pod vlastními jmény a s `FN` `musubi-t14 …`; po kontrole se smazaly (kapitola 5).

### 3.2 Podmíněný zápis

| požadavek | odpověď |
| --- | --- |
| `PUT` nového jména s `If-None-Match: *` | `201`, tělo `Created` (`text/plain`), `ETag` |
| `PUT` nového jména bez podmínky | `201`, tělo `Created`, `ETag` |
| `PUT` s `If-Match: <aktuální etag>` | **`204`**, prázdné tělo, nový `ETag` |
| `PUT` s `If-Match: <zastaralý etag>` | **`412`**, tělo `Persist Error`; kontakt i etag beze změny |
| `PUT` s `If-None-Match: *`, kontakt existuje | **`403`** `Forbidden`, kontakt nepřepsán (3 vzorky) |
| `PUT` s `If-Match: *`, kontakt existuje | **`412`**, kontakt nezměněn |
| `PUT` s `If-Match: *`, kontakt neexistuje | **`404`**, nic nevzniklo |
| `DELETE` s `If-Match: <zastaralý etag>` | **`204`, kontakt smazán** (`GET` → `404`; 3 vzorky) |
| `DELETE` s `If-Match: <aktuální etag>` | `204` |
| `DELETE` neexistujícího kontaktu | `204` (3 vzorky) |

- **`If-Match` s etagem u `PUT` funguje podle RFC.** `403` z vdirsyncer #1145 se neopakoval: aktuální etag dal `204`, zastaralý `412`.
- **`DELETE` na CardDAV `If-Match` ignoruje.** Zastaralý etag kontakt smaže stejně jako aktuální a smazání neexistujícího kontaktu vrací `204`. Podmíněné smazání kontaktu na iCloudu neexistuje.
- **Hvězdičky jsou na CardDAV jinak než na CalDAV (K13b).** `If-None-Match: *` přepsání existujícího kontaktu zabrání, ale kódem `403`, ne `412`. `If-Match: *` neprojde nikdy (`412` na existujícím, `404` na chybějícím). Na CalDAV naopak `If-None-Match: *` existující prostředek přepíše a `If-Match: *` chybějící vytvoří. Jedno pravidlo pro oba protokoly tedy zní: hvězdičky neposílat.

### 3.3 Tělo

Kontakt ve vCard 3.0 od kodeku (`PRODID`, `UID`, `FN`, `N`, `EMAIL;TYPE=INTERNET`) vrátil `GET` **bajt po bajtu stejný**, se stejným etagem jako v odpovědi na `PUT`. iCloud nic nepřidal ani nepřeuspořádal.

## 4. CalDAV

### 4.1 Kalendář a podmíněný zápis

- `MKCALENDAR` s `supported-calendar-component-set` `VEVENT`: `201`, prázdné tělo.
- Vytvoření pod jménem `musubi-t14-<UUID>.ics` bez podmínky (profil `icloud` hvězdičky neposílá): `201`, **prázdné tělo, jen `ETag`** (`content-length: 0`). Etag z `PUT` je shodný s `getetag` při následném `GET`, i když iCloud tělo přepsal (4.2). Stejně jako u VTODO v K13b.
- `PUT` s `If-Match: <aktuální>`: `204`, prázdné tělo, nový etag. Se zastaralým: `412`, prázdné tělo.
- `DELETE` s `If-Match: <zastaralý>`: **`412`**, událost zůstala. S aktuálním: `204`. Neexistující: `404`. **Na rozdíl od CardDAV je smazání na CalDAV podmíněné** (potvrzuje K13b).

### 4.2 Přepis těla, výjimka a EXDATE

Série `FREQ=WEEKLY;COUNT=4` od 7. 12. 2026 9:00 `Europe/Prague`, `DURATION:PT30M`. Postup: vytvoření → změna `SUMMARY` → přidání výjimky 14. 12. (posun na 11:00 a jiný název) → EXDATE 21. 12. → změna názvu výjimky. Každá úprava byla záplata nad tělem z posledního `GET` a šla s `If-Match`.

| krok | `PUT` | uložené tělo |
| --- | --- | --- |
| vytvoření (kodek: krátká `VTIMEZONE` se dvěma pravidly před `VEVENT`) | `201` | **přepsané:** `VTIMEZONE` nahrazena úplnou historií zóny od roku 1850 se `X-LIC-LOCATION` (17 řádků pryč, 132 nových) a přesunutá **za** všechny `VEVENT` |
| změna `SUMMARY` | `204` | bajt po bajtu jako odeslané |
| přidání výjimky (`RECURRENCE-ID`) | `204` | bajt po bajtu jako odeslané |
| přidání `EXDATE` | `204` | bajt po bajtu jako odeslané |
| změna výjimky | `204` | bajt po bajtu jako odeslané |

Druhá událost (denní série) šla rovnou s výjimkou a `EXDATE` a s krátkou `VTIMEZONE`:

- Vytvoření: přepsaná jen `VTIMEZONE` (stejně jako výše, za oběma `VEVENT`). Řádky obou `VEVENT` včetně `RRULE`, `EXDATE`, `RECURRENCE-ID`, `DTSTAMP` a `LAST-MODIFIED` zůstaly beze změny. `decode` odeslaného a uloženého těla dává **stejnou položku**.
- Úprava s `If-Match`, která znovu poslala naši krátkou `VTIMEZONE`: `204` a iCloud ji znovu nahradil svou. Uložené tělo se bajt po bajtu rovná záplatě téhož pole nad tělem z iCloudu.

**Pravidlo přepisu:** iCloud nahradí každou `VTIMEZONE`, která není jeho, svou úplnou verzí a dá ji na konec kalendáře, a to při vytvoření i při úpravě. Na `VEVENT` (master, výjimky, `EXDATE`, `RRULE`) nesahá a nepřidává `X-APPLE-*`. Tělo, které už iCloudovu `VTIMEZONE` nese, uloží beze změny.

**Vrstva záplat K4 na iCloudu funguje:** záplata nad přepsaným tělem změnila jen cílové řádky, výjimku i `EXDATE` uložil iCloud beze změny a konečné tělo se dekóduje na očekávanou položku (název série, `RRULE`, výjimka 14. 12. v 11:00 s novým názvem, 21. 12. `excluded`, zóna a začátek beze změny).

Nález pro K4: první výjimku jde přidat jen jako celou mapu `{"recurrenceOverrides": {"<klíč>": {…}}}`. Ukazatel `recurrenceOverrides/<klíč>` na položce bez výjimek kodek odmítne (`the pointer's parent does not exist`), protože prázdná mapa v kanonické položce chybí. Další výjimky a `EXDATE` už ukazatelem jdou.

## 5. Úklid

Kontakty se smazaly jednotlivě během kontroly (zbylý `D` při úklidu). Události se smazaly s `If-Match`, pak kalendář `DELETE` (`204`) až po kontrole, že je prázdný (K13b 4.5: smazání kalendáře nesmaže členy). Ověření: `GET` každého založeného kontaktu a události `404`, `PROPFIND` na kalendář `404`, v calendar home ani v carddav home není nic s `musubi-t14`, adresář `card/` nemá žádný kontakt `musubi-t14`. iCloud si smazané kontakty a kalendáře zřejmě drží v „Nedávno smazaných“ na iCloud.com (K13b); do CalDAV/CardDAV se nevracejí.

## 6. Hodnoty profilu `icloud`

| hodnota | T14 | zdroj |
| --- | --- | --- |
| `star_preconditions` | **`false`** | CalDAV: `If-None-Match: *` přepíše, `If-Match: *` vytvoří (K13b 4.2). CardDAV: `If-None-Match: *` → `403`, `If-Match: *` → vždy `412`/`404` (3.2) |
| `carddav_if_match` | **`Verified`** pro `PUT` | `204` s aktuálním, `412` se zastaralým etagem (3.2) |
| kontakty: `conditional_update` | `StrongValidator` | 3.2 |
| kontakty: `conditional_delete` | **`None`** | `DELETE` s `If-Match` se nevynucuje (3.2) |
| události a úkoly: `conditional_update`, `conditional_delete` | `StrongValidator`, `StrongValidator` | 4.1, K13b 4.2 |
| `client_id` | jméno prostředku = id umístění (UUID); vytvoření bez hvězdičky | 4.1 |

## 7. Dopad

- **K6, CardDAV `If-Match`:** větev `carddav_if_match: Forbidden` (`GET` + porovnání před `PUT`) pro iCloud netřeba; úprava kontaktu je podmíněná jako na CalDAV.
- **K6, smazání kontaktu na iCloudu je nepodmíněné.** Profil podle plánu 5.3 (`star_preconditions`, `carddav_if_match`) to neumí vyjádřit. Navrhuji do profilu přidat fakt o `DELETE` na CardDAV (např. `carddav_delete_if_match: Ignored`) → `conditional_delete: None` u kontaktů iCloudu a doručení smazání jako `GET` + porovnání validátoru těsně před `DELETE`, s rizikem R5 (změna mezi `GET` a `DELETE` se ztratí). Úprava plánu je mimo T14.
- **`204` na smazání neexistujícího kontaktu:** `locate` po nejistém smazání na CardDAV nerozliší „smazal jsem já“ od „už neexistovalo“. Pro výsledek je to jedno (prostředek neexistuje), pro žurnál ne.
- **Vytvoření:** jen pod novým jménem (UUID) a bez hvězdiček. Po nejistotě rozhoduje `GET`. Odpověď na `PUT` nemá tělo (CalDAV prázdné, CardDAV `Created`), takže doručení vždy hlásí „dočíst“ a nový základ je tělo z `GET`, ne odeslané.
- **Přepis těla:** jen `VTIMEZONE`. Falešný DAV v režimu `icloud` má při `PUT` nahradit cizí `VTIMEZONE` delší verzí a přesunout ji na konec, ostatní řádky nechat. Etag z `PUT` platí pro přepsané tělo.
- **Neověřeno:** `429`/`503`/`Retry-After` při zápisu (nenastaly), `507`, RSVP (druhý účet chybí).
