# Fáze 3: pozvánky a odpovědi v Googlu (T9)

Stav: hotovo · datum: 2026-12-12 · plán: [T9](../../plan/phase3.md#t9-pozvánky-a-odpovědi-v-googlu-spouští-koordinátor), [K8](../../plan/phase3.md#k8-rsvp-a-změny-organizátora) · otázky: [O5, O6](../phase0/providers.md#o5-sendupdates-a-potlačení-pro-jednotlivého-účastníka)

## 1. Otázka

O5: co pošle Google pozvanému při `sendUpdates=none` a `all` (přidání účastníka, změna času, zrušení) a kdy se událost pozvanému s účtem Google objeví v kalendáři. O6: drží se `attendees[].responseStatus`, který zapíše organizátor, u účastníka s účtem Google i mimo Google? Pro K8 navíc: RSVP pozvaného přes `PATCH` vlastního `responseStatus` s `If-Match` a co s odpověďmi udělá změna času organizátorem.

## 2. Metoda a omezení

- 2026-12-12, tři adresy, které vlastní uživatel (plán 11.1): **organizátor A** = testovací účet Google, **pozvaný C** = druhý účet Google, **pozvaný X** = adresa mimo Google. Jiná adresa se do události nedostala.
- T9 běžela v rámci živé kontroly K11, proto nesou její objekty předponu K11, ne `musubi-t9-`: kalendář `musubi-k11-<tag>-t9`, který T9 sama založila u A, a v něm jedna událost `musubi-k11-<tag>-t9a` na 28. 12. 2026, založená se `sendUpdates=none` a bez účastníků. Po kontrole smazaný kalendář i tenant.
- A zapisoval skriptem přímo do Calendar API (mimo repozitář, stdlib Python, tokeny ze souborů 0600). C byl připojený do `musubi-syncd` (tenant jen pro T9) přes zachytávací proxy, která pro syrové požadavky C podržela jeho přístupový token; po kontrole token odvolán (`revoke` `200`, další požadavek `401`) a soubory s tokeny a adresami smazány.
- Pošta: ve schránce C pracovník otevřel jen e-maily, jejichž předmět nese název události `musubi-k11-<tag>-t9a`; schránku X zkontroloval vlastník.
- Jen jeden účet Google jako pozvaný a jeho nastavení skrývá pozvánky od neznámých odesílatelů (3.1). Druhou hodnotu nastavení „Add invitations to my calendar" T9 nezkoušela: osobní účet vlastníka se pro T9 neměnil.

## 3. Výsledky

### 3.1 Kdy pozvaný událost uvidí (O5)

- Nastavení C: `hideInvitations=false`, `hideInvitationsSetting=UNKNOWN_SENDERS` (zobrazit jen pozvánky od známých odesílatelů). Koncový bod nastavení `autoAddInvitations` vrací `404`.
- Organizátor A je pro C neznámý odesílatel. Událost se do kalendáře C nedostala ani se `sendUpdates=none`, ani se `sendUpdates=all`. **Objevila se až poté, co C odpověděl z e-mailu** (tlačítko „Ano" v Gmailu).

### 3.2 E-maily (O5)

| krok A | `sendUpdates` | C (Google) | X (mimo Google) |
| --- | --- | --- | --- |
| přidání C a X do existující události | `none` | nic | nic |
| změna času | `none` | nic | nic |
| odpověď `accepted` za C a X | `none` | nic | nic |
| změna času | `all` | „Updated invitation from an unknown sender" | „Updated invitation" |
| druhá změna času | `all` | „Updated invitation" | „Updated invitation" |
| zrušení (smazání) | `all` | „Cancelled event" | „Cancelled event" |

- `none` neposlal žádný e-mail, ani při přidání účastníků, změně času nebo zápisu odpovědi.
- **Pozvaný, kterého organizátor přidal se `none`, nikdy nedostane původní pozvánku:** první e-mail je až „Updated invitation" u další změny se `all`. Proto musubi u schůzky s účastníky `none` nepoužívá (plán 5.5) a přidání účastníka jde se `sendUpdates=all`.
- Po zrušení je kopie u C `status: cancelled`.

### 3.3 Odpověď zapsaná organizátorem (O6)

- A zapsal `responseStatus=accepted` za C i za X. **Zápis se drží** (opakované čtení u A i u C).
- **Změna času se `sendUpdates=all` vrátí odpovědi všech účastníků kromě organizátora na `needsAction`**: zapsané organizátorem i vlastní odpověď pozvaného (`declined` od C → `needsAction`).
- Odpověď za jiného účastníka tedy vydrží jen do další změny času a pozvaného přesvědčí, že na schůzku kývl, i když neodpověděl. Musubi ji ve fázi 3 nezapisuje (O6, plán 11.2).

### 3.4 RSVP pozvaného (K8)

- C `PATCH`em vlastního záznamu v `attendees` (`responseStatus`) se **zastaralým `If-Match` dostal `412`, s aktuálním `200`.**
- A změnu u sebe vidí. `musubi-syncd` účtu C ji načetl do 5 s (revize entity 1 → 3), změnu času organizátorem do 4 s a zrušení (náhrobek) do 10 s.
- `musubi-syncd` před K8 odmítal `participationStatus` i u vlastního účastníka (`422 not_own_attendee`).
- Entita u C vede organizátora pod adresou skupinového kalendáře, ve kterém A událost založil (`…@group.calendar.google.com`), s rolí `owner`. Klíče účastníků jsou jejich e-mailové adresy. Vlastní účastník C je ten, jehož adresa je id kalendáře C (u hlavního kalendáře adresa účtu), a Google ho značí `self: true`.

## 4. Dopad

- **K8 (implementováno s tímto zápisem):** API dovolí změnit `participationStatus` jen u vlastního účastníka účtu; adresu dává adaptér po kolekcích (Google: id kalendáře). Změna odpovědi kohokoli jiného, i výměnou celého `participants`, vrací `422 not_own_attendee` s poli dřív, než dojde ke kodeku. Zápis jde `PATCH`em s `If-Match`, `412` se řeší jako jiný konflikt (sloučení a nový pokus).
- **Reset odpovědí po změně času:** odpověď Googlu na `patch` nese vynulované odpovědi. Doručení ji porovná s tím, co poslalo, a rozdíl převezme jako příchozí změnu, takže entita ukáže `needs-action` bez konfliktu a další zápis starou odpověď za jiného účastníka zpátky nepošle. Falešný Google reset modeluje (FIDELITY.md, „Writes").
- **Kanál účastníka:** `GET /v1/collections` uvádí u kolekcí událostí `channel` (`provider` u Googlu, `none` u CalDAV, dokud se nezjistí podpora RFC 6638). Nový účastník v kolekci s `none` vrací `422 no_scheduling_channel`.
- **CalDAV RSVP** zůstává neověřené živě a vlastní adresu účtu (`calendar-user-address-set`) adaptér zatím nezjišťuje, takže se odpověď v CalDAV nezapisuje (`shortcut:` v `musubi-syncd`).
- **Návrh 14.6:** e-mail od Googlu dostane pozvaný až při zápisu se `all`; pozvaný se skrytými pozvánkami od neznámých odesílatelů událost v kalendáři neuvidí, dokud neodpoví z e-mailu; organizátorova změna času vynuluje všechny odpovědi.

## 5. Úklid

Smazaný kalendář T9 u A (`204`) a tenant (`204`), odvolaný token C, zastavený `musubi-syncd`, proxy a tunel, smazaný datový adresář a dočasné soubory s tokeny a adresami. U C zůstala zrušená kopie události a tři e-maily, u X tři e-maily.
