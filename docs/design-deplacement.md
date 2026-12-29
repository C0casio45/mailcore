# Déplacer un message côté serveur — conception

**Statut : conception du 2026-12-01, écrite dans le code le 2026-12-04** —
`mailcore::store::moves` (`SCHEMA_V19`), `mailsync::moves`, `mail move`, `messages.move` et
`moves.*`. Ce que la mise en œuvre a changé ou appris est en fin de document, « Ce que la mise en
œuvre a appris ». Les vrais comptes restent à essayer.

## Ce qui change, et ce qui ne change pas

Jusqu'ici, la seule écriture côté serveur est le drapeau `\Seen` (`docs/PHASE-2.md`, poussé
depuis la phase 3). Le besoin est de **ranger** : vider deux anciennes boîtes de fournisseur
d'accès, puis n'importe quel compte, Gmail compris. Ranger veut dire **déplacer** un message vers
un autre dossier du même compte, et « supprimer » veut dire **déplacer vers la corbeille**.

La décision nouvelle : **le serveur reçoit maintenant deux sortes d'écritures — `\Seen` et les
déplacements. Jamais une suppression définitive.** (Trois à la fusion du 2026-12-10 : la copie
d'un envoi dans « Envoyés », un `APPEND`, était arrivée entre-temps sur la branche principale.)
Vider la corbeille reste un geste de l'utilisateur, hors de mailcore. La rétention de la corbeille chez le fournisseur — Gmail la purge
au bout de trente jours — borne ce « jamais » : c'est le fournisseur qui efface, pas nous.

La phase 2 refusait d'écrire parce qu'« un bug de sync qui supprime du courrier n'est pas
rattrapable ». L'argument tient toujours ; ce qui a changé est qu'un déplacement **se rattrape**
— le message est dans un autre dossier, pas parti — à une condition, qui structure toute la
conception : **aucune commande ne peut retirer d'un dossier autre chose que les UID qu'on a
désignés.**

## Le piège qui décide de tout : `EXPUNGE` et `CLOSE`

Sans `MOVE`, déplacer est `COPY`, puis `\Deleted`, puis une purge. Or la purge IMAP de base —
`EXPUNGE` — retire **tous** les messages marqués `\Deleted` du dossier, y compris ceux qu'un autre
client a marqués et qu'il comptait garder jusqu'à sa propre purge. Thunderbird tourne en parallèle
sur ces comptes. `CLOSE` fait la même purge, en silence, en refermant le dossier.

D'où trois règles :

- **`UID MOVE` (RFC 6851)** quand le serveur annonce `MOVE` : atomique côté serveur, rien à purger ;
- sinon **`UID COPY` + `UID STORE +FLAGS.SILENT (\Deleted)` + `UID EXPUNGE`** — ce dernier vient
  d'`UIDPLUS` (RFC 4315) et ne purge **que les UID nommés** ;
- ni `MOVE` ni `UIDPLUS` : **refus**, écrit sur la ligne, en français. Jamais `EXPUNGE`, jamais
  `CLOSE` — le client n'émet aujourd'hui ni l'un ni l'autre, et un contrôle négatif le verrouille.

Second piège, plus discret : **`BODY[]` sous `SELECT` pose `\Seen`.** La moisson lit sous
`EXAMINE`, où ce n'est pas le cas. Toute lecture faite pendant une poussée — la vérification après
coupure, plus bas — demande `BODY.PEEK[]`.

## Le schéma : `SCHEMA_V19`, une table d'intentions

```sql
CREATE TABLE moves (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    -- La copie à déplacer : un UID ne vaut que sous sa validité, écrite avec lui.
    folder_id     INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid           INTEGER NOT NULL,
    uidvalidity   INTEGER NOT NULL,
    message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    -- La cible : un dossier connu, ou un chemin à créer (`--create`), jamais les deux.
    target_id     INTEGER REFERENCES folders(id) ON DELETE CASCADE,
    target_path   TEXT,
    state         TEXT NOT NULL,     -- voir ci-dessous
    asked_at      INTEGER NOT NULL,
    tried_at      INTEGER,
    last_error    TEXT,              -- la phrase du refus, composée après la décision
    -- Le témoin de `copying` : l'état de la cible juste avant le `COPY`.
    target_validity_before INTEGER,
    target_uidnext_before  INTEGER,
    -- Ce que `COPYUID` a dit de la copie faite, en `copied`.
    copied_uid    INTEGER,
    copied_validity INTEGER,
    UNIQUE (folder_id, uid),
    CHECK ((target_id IS NULL) <> (target_path IS NULL))
);
CREATE INDEX moves_by_ref ON moves (folder_id, message_id);
```

**Une ligne par copie, pas par message** — la leçon de `flag_pushes` : le serveur connaît des UID
dans des boîtes. Un geste sur un message dans un dossier vise toutes ses copies **de ce dossier**,
et rien ailleurs ; ses autres références (l'archive Gmail, une copie identique ailleurs) ne bougent
pas.

**`AUTOINCREMENT`** pour la raison de `SCHEMA_V16` : `--cancel <n>` désigne une ligne par son
numéro, et un numéro réutilisé annulerait un autre geste.

**`message_id` est dénormalisé, sans risque** : sous une même validité, un UID désigne toujours le
même contenu. Il sert l'affichage (masquer la référence) et le report après renumérotation.

### Les états

| état | ce qui est sûr | qui peut y toucher |
|---|---|---|
| `pending` | rien n'est parti | geste (recible, annule), poussée (prend) |
| `moving` | `UID MOVE` peut-être parti | poussée seule |
| `copying` | `UID COPY` peut-être parti | poussée seule |
| `copied` | le serveur a dit avoir copié ; la source reste à purger, **après vérification**. La copie est **connue** si `copied_uid` la désigne, **inconnue** sinon | poussée ; geste (annule) **tant que la copie est inconnue** |
| `refused` | le serveur, ou une règle, a refusé **avant toute écriture** ; rien n'a bougé | geste (recible, annule, `--retry`) |

**`refused` ne s'atteint qu'avant la première écriture chez le serveur.** Un `NO` sur `UID MOVE`
ou `UID COPY` n'a rien laissé — `MOVE` est atomique, et la RFC 3501 §6.4.7 oblige un `COPY` refusé
à remettre la cible dans son état d'avant. Un `NO` sur `UID STORE \Deleted` ou `UID EXPUNGE`, lui,
arrive **après** la copie — une boîte où l'on peut lire mais pas supprimer : la ligne reste
`copied`, avec son `last_error`, et chaque passage reprend à la purge, jamais au `COPY`. Sans cette
règle, `--retry` ferait `refused` → `pending` → un second `COPY`, le doublon que tout le reste
existe pour empêcher. Une telle ligne masque le message dans la source — sa copie y est marquée
`\Deleted`, et la cible l'a — et `mail move --pending` dit « copié, purge refusée » avec la phrase
du serveur.

**`copied` dit qu'une copie a été faite, pas qu'elle est encore là.** Entre deux passages — une
purge refusée, une coupure —, un autre client peut supprimer la copie de la cible, ou le dossier
entier. Purger alors effaçait le seul exemplaire. Chaque passage **revérifie donc la copie avant de
purger** (étape 3 bis) ; absente, la poussée retire de la source le `\Deleted` qu'elle y avait posé,
puis rend la ligne à `pending` (`Store::release_copied`) : l'état du serveur est de nouveau celui
d'avant le geste, et le passage copie de nouveau — ou refuse, si la cible a disparu. C'est la seule
sortie de `copied` qui recopie, elle n'a lieu que sur une **réponse décisive** du serveur, et aucun
geste n'y mène.

**Une copie qu'on ne retrouve pas n'est pas une copie absente** — depuis la seconde relecture du
2026-12-04. Décisive veut dire : l'UID de la copie, sous la validité que la cible annonce, n'y est
plus ou y est marqué `\Deleted` ; ou la cible n'est plus au `LIST`. Une recherche par contenu qui ne
trouve rien ne l'est pas — la taille annoncée peut mentir, le `Message-ID` manquer —, et une ligne
sans UID de copie ne peut être vérifiée que par contenu. Elle **attend**, sans purge ni nouvelle
copie (`Store::hold_unknown_copies`, la phrase dit `mail move --cancel`), et la recherche recommence
à chaque passage. Avant, elle repartait en `pending` : un `UID COPY` répondu `OK` sans `COPYUID` chez
un serveur dont le `RFC822.SIZE` ment faisait un doublon de plus **à chaque passage**, la source
jamais purgée, le message masqué, et aucun geste n'en sortait.

**Le geste qui en sort est l'annulation, et seulement d'une copie inconnue.** `Store::cancel_move`
retire `pending`, `refused`, et `copied` **sans `copied_uid`** — le refus est dans le `WHERE`, et
`Move::cancellable` dit la même règle aux clients, un test vérifiant qu'ils sont d'accord état par
état. Le message revient dans la source ; une copie peut rester dans la cible, et la CLI comme
`moves.cancel` (`copy_may_exist`) le disent. **Rien n'est à défaire chez le serveur**, parce
qu'une ligne sans `copied_uid` ne porte jamais notre `\Deleted` :

- la purge ne part que sur une ligne dont la copie est désignée — elle refuse les autres ;
- une copie retrouvée par contenu reçoit son UID (`Store::confirm_copies`) **avant** la purge, par
  un `UPDATE … WHERE copied_uid IS <relu>` : entre la poussée et une annulation, la première
  écriture gagne. Une ligne annulée n'est pas confirmée, donc pas purgée ; une ligne confirmée ne
  s'annule plus ;
- une ligne qui perd un UID devenu sans objet — validité de la cible changée — voit d'abord sa
  marque retirée, **sur son seul UID** ; si le serveur refuse, elle garde l'UID, donc n'est pas
  annulable.

`moving`, `copying` et `copied` à copie connue restent refusés : les deux premiers ont peut-être
une commande en vol, le dernier reprend à la purge à chaque passage. **Une ligne dont le serveur
refuse de retirer la marque n'a pas de sortie** : elle garde son UID, donc ne s'annule pas — l'en
sortir rendrait à la liste un message marqué que la prochaine purge de n'importe quel client
emporterait. Elle attend que le serveur accepte.

Une ligne réussie **disparaît**, dans la transaction qui oublie la copie source : il n'y a pas
d'état `done`, comme `flag_pushes` n'a pas de ligne « poussée ».

Chaque transition vers `moving` ou `copying` est **écrite et validée avant la commande** qu'elle
décrit — la règle de la file d'envoi. Le sens de l'erreur est le même : une coupure peut laisser un
faux « peut-être parti », jamais un faux « rien n'est parti ». Mais à la différence de SMTP, **IMAP
permet de demander** : un état incertain se tranche en interrogeant le serveur, pas l'utilisateur.

## Le geste : `Store::request_moves`

Une fonction, appelée par la CLI et par l'API, dans **une transaction** :

1. trouve les copies `(folder, uid)` du message dans le dossier source, dans `remote_uids` ;
2. **refuse**, avec une phrase, ce qui ne se déplace pas :
   - un message sans copie côté serveur — un import mbox n'est jamais « déplacé » ;
   - un dossier jamais synchronisé (pas d'`UIDVALIDITY`) ;
   - une cible dans un autre compte, ou égale à la source — un chemin `--create` compris ;
   - une ligne déjà en `moving`, `copying` ou `copied` : « déplacement en cours » ;
   - un message dont une copie porte `\Deleted` — posé par un autre client et relu par la
     moisson : `MOVE` et `COPY` gardent les drapeaux, et la copie arriverait marquée dans la cible,
     que la première purge de n'importe quel client viderait. La poussée refait la question au
     serveur (étape 3), pour une marque posée depuis ;
3. écrit ou **remplace** la ligne : `INSERT … ON CONFLICT (folder_id, uid) DO UPDATE … WHERE
   moves.state IN ('pending', 'refused')`. Le dernier geste remplace le précédent, comme pour
   `\Seen` ; le refus d'une ligne prise est **dans le `WHERE`**, pas dans un `if` après lecture.

`--dry-run` appelle la même fonction de planification, sans l'étape 3 : la liste affichée est
celle que l'écriture aurait produite, pas une seconde lecture qui pourrait en différer.

**La corbeille** est le dossier du compte de rôle `trash` — l'attribut `SPECIAL-USE \Trash` quand le
serveur l'annonce, le nom sinon (`FolderKind::guess` reconnaît `Trash` et `Corbeille`). Aucun :
refus, « nommez la corbeille avec `--to` ». **Plusieurs : refus aussi** — choisir à la place de
l'utilisateur où va son courrier est exactement ce qu'un rôle deviné ne doit pas faire. Pas de
colonne de configuration de corbeille par compte : `--to` suffit au cas ambigu.

**`--create` reste un chemin**, même quand le store connaît un dossier de ce nom. Le store garde
les dossiers que le serveur n'annonce plus — la découverte n'en retire aucun —, et résoudre le chemin
au geste faisait refuser la ligne à la poussée, « relancez avec `--create` », sur une commande qui
le portait déjà. C'est la poussée, qui a le `LIST` du passage, qui sait si le dossier existe.

## Ce que la liste montre entre le geste et la poussée

**Le message quitte la liste source tout de suite, et n'entre dans la cible qu'une fois le serveur
d'accord.**

Deux façons écartées, et pourquoi :

- **retirer la référence ou la copie à l'avance.** La moisson ne redemande jamais un UID connu : une
  poussée refusée laisserait masqué pour toujours un message que le serveur a encore ;
- **une marque dans `refs.flags` ou `remote_uids.flags`.** Toutes deux sont réécrites par la
  relecture et par `refresh_ref_flags` — la leçon de `\Seen`.

Retenu : **une vue**, seule définition de « visible », que lisent la liste et les compteurs :

```sql
CREATE VIEW shown_refs AS
SELECT r.* FROM refs r
 WHERE NOT EXISTS (SELECT 1 FROM moves m
                    WHERE m.folder_id = r.folder_id AND m.message_id = r.message_id
                      AND m.state <> 'refused');
```

`refs` reste dérivée du serveur, sans exception ; annuler ou refuser **fait réapparaître** le
message sans rien reconstruire. Une ligne `refused` ne masque pas : le message est là, et la
raison se lit dans `mail move --pending`.

**Le coût est sur la requête du critère 2**, et il se mesure, il ne s'estime pas :

- `Store::page` : une sonde d'index `moves_by_ref` par ligne rendue, cent au plus ; un test vérifie
  par `EXPLAIN QUERY PLAN` que SQLite aplatit la vue et sert encore la page par `refs_folder_date` ;
- `folder_counts` parcourt toutes les références : il **soustrait** le décompte des lignes en
  attente plutôt que de sonder cent mille fois une table presque toujours vide — compté en
  **couples `(dossier, message)` distincts**, puisqu'un message à deux copies a deux lignes et une
  seule référence ;
- remesurer le défilement du critère 2 de la phase 1 avec une table vide **et** avec dix mille
  lignes en attente, au repos, trois exécutions dont on jette la première. Si la page régresse, le
  repli est une colonne `refs.leaving` — écartée d'abord parce qu'elle ferait **deux vérités** à
  tenir d'accord, ce qui finit toujours par ne plus l'être.

Restent hors de la vue, assumés : la recherche (un message en partance reste trouvable, il existe),
et le champ « dossier » de l'index plein texte, qui ne suit déjà pas les déplacements faits par un
autre client — défaut antérieur, à traiter à part.

## La poussée : `mailsync::moves::push_moves`

### Où elle tourne

Dans `sync_account_over`, **après** `discover` et `enable`, **avant** `statuses` :

```
discover → enable → [pour chaque dossier avec des lignes : push_seen, puis push_moves] → statuses → boucle
```

- **avant `statuses`**, parce que l'instantané `LIST-STATUS` doit voir le résultat : la source a
  perdu des messages, la cible en a gagné, et toutes deux sont relues dans le même passage. Une
  poussée faite dans la boucle laisserait une cible déjà sautée attendre le passage suivant ;
- **`push_seen` d'abord**, pour que le drapeau voyage avec le message : un `\Seen` en attente sur
  une copie déplacée ensuite tomberait sur un UID disparu ;
- `harvest_watched` **n'appelle pas** `push_moves` : corrigé à l'écriture, voir plus bas ;
- `up_to_date` gagne le refus de tête : une ligne `pending`, `moving`, `copying` ou `copied` est,
  avec `\Seen`, une raison locale de ne pas sauter le dossier. C'est le point que `CLAUDE.md`
  désigne pour tout nouvel état poussable.

Côté démon, rien de nouveau : c'est le job `Kind::Sync`. La règle 3 tient — le geste écrit une
ligne et rend la main.

### Un seul pousseur par store

La coquille, le démon et `mail move` peuvent ouvrir le même store. Deux `UID COPY` du même message
feraient deux copies. La poussée prend donc un **verrou de fichier du store** (`moves.lock`, la
forme de `Store::lock_delivery`), **sans attendre** : déjà pris, le pré-passage est sauté — l'autre
pousseur est en train de faire le travail — et les lignes restent pour le passage suivant. Sous le
verrou, une ligne se **prend** par un `UPDATE … WHERE state = <état relu> AND target_id IS <cible
relue> AND target_path IS <chemin relu>` (la forme de `claim_outgoing`) : l'état seul ne suffit pas,
une ligne **reciblée** reste `pending` et partirait vers l'ancienne cible. Le lot est ensuite
**relu après la prise** ; une fois prise, une ligne refuse tout geste, donc cette lecture est
stable.

### L'algorithme, par dossier source

Le travail se groupe par `(source, cible)` en ensembles d'UID, par lots bornés comme ceux de la
moisson.

0. **Les refus qui ne demandent aucune commande, d'abord** : ni `MOVE` ni `UIDPLUS` dans les
   capacités relues après authentification, ou la règle Gmail ci-dessous. Une ligne `pending` est
   alors `refused` **avant** le `SELECT` et avant tout `CREATE` — sinon un dossier serait créé chez
   le serveur sur une ligne qui dit « rien n'a été touché ». Une ligne déjà `copied` n'est pas
   concernée : elle reprend à la purge, qui demande `UIDPLUS` et qu'elle a eu.
1. **`SELECT` de la source** — le droit d'écrire, au dernier moment, pour ce dossier seulement.
   **`[READ-ONLY]` dans la réponse étiquetée est un refus**, avant toute écriture : le serveur peut
   accepter le `SELECT` d'une boîte où ce compte ne peut pas écrire (RFC 3501 §6.3.1). Sans ce
   refus, la copie partait, la purge était refusée, et la cible gardait un double que rien ne
   termine.
2. **Validité** : l'`UIDVALIDITY` rendue doit être celle de la ligne **et** celle du store. Sinon,
   rien ne part (voir plus bas).
3. **Présence** : `UID FETCH <ensemble> (UID FLAGS)`. Un UID absent est **déjà parti** — déplacé par
   nous avant une coupure, ou par un autre client. Dans les deux cas la source ne l'a plus : la
   ligne se termine en oubliant la copie, sans commande. C'est ce qui rend toute reprise idempotente
   sans dépendre de la façon dont un serveur répond à un `UID MOVE` sur un ensemble vide. Un UID
   présent qui porte `\Deleted` sur une ligne qui n'est pas `copied` — la marque d'un autre client,
   posée après la moisson — ne part pas : refus, « marqué supprimé ».

   **3 bis. Ce que la cible a**, avant de refaire et avant de purger : pour un `copying`, la copie
   a-t-elle eu lieu (tableau des coupures) ; pour un `copied` d'un passage précédent, la copie y
   est-elle **encore**. Par son UID sous la validité du `COPYUID` ; par contenu sinon — les
   tailles, puis `BODY.PEEK[]` des tailles égales, haché ; et si la taille n'a rien désigné,
   `UID SEARCH HEADER Message-ID "<id>"` dans toute la cible, puis `BODY.PEEK[]` des candidats
   non marqués, haché (voir « Ce qui fait une copie », plus bas). Une copie retrouvée par contenu
   pour un `copied` reçoit son UID **avant** la purge (`Store::confirm_copies`). Absente **de façon
   décisive** — l'UID connu n'y est plus, ou la cible n'est plus listée : la marque `\Deleted` de la
   source est retirée (`UID STORE … -FLAGS.SILENT (\Deleted)`), **puis** la ligne revient à
   `pending` — dans cet ordre, sinon la copie refaite emporterait la marque. **Une copie de la
   cible marquée `\Deleted` n'est pas une copie** : c'est un double qu'un autre client a supprimé
   sans purger, et sa purge suivante l'emportera. Et ni trouvée ni décisivement absente — une
   recherche par contenu vide, une cible sans `UIDVALIDITY`, un message dont le store n'a plus le
   contenu — **on ne sait pas** : un `copied` attend, sans purge ni retour à `pending`, annulable.
   Un `copying` non retrouvé est recopié : sa commande n'a peut-être jamais porté (test 29). Le
   résidu, dit exactement : chaque `COPY` qui laisse la ligne `copying` — réponse perdue, ou
   `COPYUID` qui ne cite pas l'UID — peut faire un double, si la copie est introuvable par la
   taille et par le `Message-ID` aux mêmes octets. Un serveur qui omettrait le même UID de chaque
   `COPYUID` en ferait un par passage.
4. **La cible existe**, seulement s'il reste quelque chose à déplacer : elle a un `remote_name`.
   Pour un `target_path` (`--create`) : `CREATE`, avec
   le chemin converti au séparateur que le `LIST` du passage annonce et encodé en UTF-7 modifié ;
   un « existe déjà » (`[ALREADYEXISTS]`, ou un `NO` suivi d'un `LIST` qui la montre) vaut succès ;
   puis `upsert_folder` sous le chemin que la découverte lui donnera, `set_remote_name`, et les
   lignes pointent le dossier. **Un seul `CREATE` par chemin et par passage**, d'une source à
   l'autre. Un niveau du nom qui contient le séparateur du serveur est refusé avant le `CREATE` :
   « Projet v1.2 » sur un serveur à `.` créerait `Projet v1` et son enfant `2`. Sans `--create`, un
   `[TRYCREATE]` du serveur est un refus : « le dossier n'existe pas sur le serveur, et le
   geste ne demandait pas de le créer ». Aucune phrase de refus ne cite d'option : une coquille les
   affiche aussi, et `mail move` ajoute la sienne.
5. **Selon les capacités**, relues après authentification :
   - **`MOVE`** : ligne → `moving` (validée), puis `UID MOVE <ensemble> <cible>`. Le `COPYUID` arrive
     en réponse non étiquetée quand le serveur a aussi `UIDPLUS`. **L'`OK` ne vaut pas une source
     vide** : la présence se redemande, et un UID encore là reste `moving` ;
   - **`UIDPLUS` sans `MOVE`** : témoin d'abord — `STATUS <cible> (UIDNEXT UIDVALIDITY)`, écrit avec
     l'état `copying` et validé —, puis `UID COPY`. Le `COPYUID` de la réponse étiquetée passe en
     `copied` (validé) **les seules lignes qu'il cite** : un UID qu'il ne cite pas reste `copying`,
     et le passage suivant le cherche avant d'en refaire une copie. Sans `COPYUID` du tout, les
     lignes passent à `copied` et leur purge attend la vérification du passage suivant — qui, ne
     trouvant pas la copie, attend encore et ne recopie jamais. Puis
     `UID STORE <ensemble> +FLAGS.SILENT (\Deleted)` et `UID EXPUNGE <ensemble>`, sur **nos** UID
     seulement — et la présence redemandée après l'`OK`, comme pour `MOVE` ;
   - **ni l'un ni l'autre** : déjà `refused` à l'étape 0, avec « le serveur n'annonce ni MOVE ni
     UIDPLUS : déplacer demanderait une purge qui emporterait aussi les messages qu'un autre client
     a marqués supprimés. Rien n'a été touché. »
6. **Le store**, dans une transaction : `forget_copy` de chaque copie source (la référence part
   avec la dernière), suppression des lignes **telles qu'elles ont été prises** — état et cible
   compris, comme `forget_pending_seen` n'oublie que le sens poussé —, et, si un `COPYUID` est
   connu **et** que la validité qu'il annonce est celle que le store a de la cible **et** que le
   store ne connaît pas déjà cette copie : `record_copy` dans la cible avec les drapeaux de la
   copie source **moins `\Deleted`**, `insert_ref`, `refresh_ref_flags`. Une copie déjà moissonnée
   garde les drapeaux du serveur — un autre client l'a peut-être lue entre la copie et la purge, et
   sous `CONDSTORE` rien ne la ferait relire. Sans ça, vider un dossier de dix mille messages vers la corbeille
   retéléchargerait les dix mille corps à la moisson suivante de la corbeille — la dédup
   n'écrirait aucun blob, mais la bande passante serait repayée. Sans `COPYUID`, ou sous une autre
   validité, la moisson de la cible les trouve, comme n'importe quelle arrivée.

Un refus du serveur sur un lot se range sur ses lignes (`last_error`, `tried_at` ; `refused`
seulement avant la première écriture, voir les états) et n'interrompt ni les autres lots ni la
moisson — la règle de `push_seen`. Une erreur réseau
interrompt le passage ; les lignes restent dans leur état, et c'est ce que la section suivante
couvre.

Le refus de Gmail en plus (capacité `X-GM-EXT-1`) est décrit plus bas.

## Les fenêtres de coupure, et pourquoi chacune est sûre

La propriété : **après n'importe quelle coupure suivie d'une reprise, le message est dans la cible
au moins une fois, la source ne l'a plus, et la cible ne l'a pas deux fois de notre fait.**

| coupure | état laissé | la reprise |
|---|---|---|
| avant toute commande | `pending` | pousse normalement |
| `moving` validé, `UID MOVE` pas parti ou pas répondu | `moving` | présence (étape 3) : absent → fini ; présent → `MOVE` n'a pas eu lieu (il est atomique), on le refait |
| `MOVE` fait, store pas écrit | `moving` | absent → fini ; la cible trouve la copie à sa moisson |
| `copying` validé, `UID COPY` exécuté, réponse perdue | `copying` | **on ne recopie pas avant d'avoir demandé** : sous la validité du témoin, `UID FETCH <uidnext_before>:* (UID RFC822.SIZE)` dans la cible, puis `BODY.PEEK[]` des seules tailles égales, hachées et comparées au `blob_hash` du message ; rien par la taille → par `Message-ID`, mêmes octets exigés. Trouvé → `copied` ; non trouvé → `COPY` refait — un double possible à chaque `COPY` qui laisse la ligne `copying` (étape 3 bis). Validité de la cible changée : même recherche sur tout le dossier |
| `UID COPY` répondu `OK` **sans `COPYUID`** | `copied`, sans `copied_uid` | pas de purge dans le passage. Le suivant cherche par taille puis par `Message-ID`. Trouvée aux mêmes octets : son UID est écrit (`confirm_copies`), puis purge. Non trouvée : **la ligne attend** — ni purge, ni `COPY` —, annulable, et la recherche recommence au passage suivant |
| `copied`, avant `\Deleted` ou avant `UID EXPUNGE` | `copied` | la copie se revérifie dans la cible (étape 3 bis). Présente : pas de `COPY` ; `STORE +FLAGS (\Deleted)` et `UID EXPUNGE` refaits — tous deux idempotents. Absente de façon décisive — son UID parti sous la même validité, supprimée par un autre client entre-temps : `-FLAGS (\Deleted)` sur la source, puis `pending`. Cible renumérotée et copie non retrouvée : `-FLAGS (\Deleted)` sur notre UID, l'UID oublié, la ligne attend, annulable |
| `UID EXPUNGE` fait, store pas écrit | `copied` | présence : absent → fini |
| `confirm_copies` écrit, purge pas partie | `copied`, UID connu | la copie se revérifie par son UID, puis purge ; l'annulation est refusée dès l'écriture de l'UID |
| annulation d'un `copied` sans UID | ligne retirée | rien chez le serveur : la source n'a jamais porté notre marque ; une copie peut rester dans la cible, et la phrase le dit |

La vérification par contenu ne demande pas que la copie trouvée soit **la nôtre** : la propriété
est « au moins une copie dans la cible », et une copie identique déjà présente la satisfait. C'est
l'adressage par contenu appliqué à la reprise.

### Ce qui fait une copie, quand la taille ne désigne rien

**Les mêmes octets, et rien d'autre** — décidé le 2026-12-04. Le `Message-ID` sert à **trouver des
candidats**, jamais à conclure : `SEARCH HEADER` compare par sous-chaîne sans casse (RFC 3501
§6.4.4), et un même `Message-ID` désigne couramment plusieurs messages différents — le même
courrier reçu directement et par une liste, un renvoi, un brouillon et son envoi. Chaque candidat
non marqué `\Deleted` est lu en `BODY.PEEK[]` et haché ; seul un hachage égal au `blob_hash` du
message fait une copie. Seize candidats au plus, les plus récents, et un exemplaire de la cible ne
vaut que pour une ligne, comme par la taille. Un message sans `Message-ID`, ou dont l'identifiant ne
tient pas dans une chaîne citée — vide, retour à la ligne, contrôle, hors ASCII —, n'est pas cherché
ainsi : rien ne part.

Pourquoi rien de plus lâche, même quand les octets ne diffèrent « que » par un en-tête ajouté :
**une fausse correspondance purge la source alors que la cible n'a qu'un homonyme** — un autre
message de même `Message-ID`. Le message rangé n'existerait plus nulle part. Exiger les mêmes octets
ne peut pas perdre de message : au pire, une copie réelle mais réécrite par le serveur n'est pas
reconnue, la ligne attend, et l'utilisateur l'annule — un doublon possible dans la cible, que la
phrase annonce, jamais une perte.

Pendant la fenêtre `copied`, la source porte des messages `\Deleted` : Thunderbird peut les
afficher barrés, ou les purger lui-même. Les deux sont sans dommage tant qu'une copie existe dans
la cible — et c'est ce que l'étape 3 bis revérifie avant chaque purge.

## `UIDVALIDITY`

**Une ligne ne part que sous sa validité**, comparée à celle que le `SELECT` rend **avant** toute
commande d'écriture — l'ordre corrigé le 2026-10-19 pour `\Seen`, d'emblée ici. Si elle a changé :
aucune commande, et la moisson du dossier qui suit voit la renumérotation.

Elle fait alors pour les déplacements ce qu'elle fait pour les marques : **avant**
`forget_folder`, elle relit les lignes **par message** (`pending_moves_by_message`, jointure sur
`remote_uids` qui porte encore l'ancienne numérotation) ; `forget_copies` efface les lignes avec
les copies, dans la même transaction ; après la moisson, les gestes sont **reposés par
`request_moves`** sur les nouveaux UID et la nouvelle validité, en gardant état et colonnes de
témoin — une ligne `copied` reste `copied`, son `copied_uid` désigne une copie de la **cible**, que
la renumérotation de la source n'a pas touchée. Un message qui n'est pas revenu dans la source perd
son geste, journalisé : il n'y a plus rien à déplacer. Le message qui a hérité de l'ancien UID n'est
jamais touché — c'est le test.

`forget_copy` (un UID disparu à la moisson) retire aussi la ligne de cette copie : la source ne l'a
plus, le geste est sans objet.

## Gmail

**Ce qui suit est la documentation de Gmail, pas une mesure** : à vérifier sur un vrai compte,
un message d'essai, avant d'y vider quoi que ce soit.

Un dossier Gmail est une **étiquette**, et déplacer change des étiquettes. Gmail annonce `MOVE` ;
c'est le chemin pris, jamais le repli — sa purge suit un réglage du compte (« archiver »,
« corbeille », « supprimer définitivement ») qu'on ne lit pas.

Ce qui est pris en charge :

- **n'importe quel dossier → la corbeille** (`\Trash`, « [Gmail]/Corbeille » chez un compte en
  français) : Gmail retire le message de toutes ses étiquettes et de « Tous les messages » ;
- **la boîte de réception ↔ une étiquette ordinaire** : l'étiquette change, le message reste dans
  « Tous les messages ».

Ce qui est **refusé à la poussée**, sur un serveur qui annonce `X-GM-EXT-1` et d'après les
attributs du `LIST` du passage : une source `\All` vers autre chose que `\Trash` (sortir de « Tous
les messages » n'a pas de sens défini), et une cible `\All`, `\Flagged` ou `\Important` (des vues,
pas des rangements). La phrase le dit et renvoie ici.

Conséquence visible : le message déplacé de la boîte de réception vers la corbeille disparaît
aussi de la référence « Tous les messages » — à la moisson suivante de ce dossier, pas au geste.

## La surface

### CLI : `mail move`

```
mail move --account <n> [--from <dossier>] (--to <dossier> [--create] | --trash) [--dry-run] <id>...
mail move --account <n> --from <dossier> --all (--to <dossier> [--create] | --trash) [--dry-run]
mail move --pending                 # les lignes, leur état, leur refus
mail move --cancel <n>              # pending, refused, ou copied sans copie connue ; refus dans le WHERE
mail move --retry <n>               # refused → pending
```

- les `<id>` sont ceux que `mail search` affiche, donc des **contenus** : `--from` est exigé
  quand le message a des références dans plusieurs dossiers du compte ;
- `--dry-run` liste exactement ce qui partirait : dossier source, UID, date, expéditeur, sujet,
  cible (« à créer » le cas échéant), et les refus avec leur raison. Il n'ouvre aucune connexion
  et n'écrit rien — vérifié sur la base **et** sur le `-wal` ;
- sans `--dry-run`, en local : les lignes, puis un passage de synchronisation du compte, qui
  pousse puis relit — comme `mail send` remet lui-même. Avec `--daemon` : la méthode d'API, puis
  le suivi du job.

### API du démon

- `messages.move` `{folder, ids, to | trash, create}` → `{staged, refused, job}` : écrit par
  `request_moves`, puis met un `Sync` du compte en file **sauf si un job en file le couvre** — la
  règle de `watch::covered`, un job en cours ne couvre pas ce qui arrive pendant qu'il tourne ;
- `moves.list`, `moves.cancel`, `moves.retry`. `moves.list` dit `cancellable` d'après
  `Move::cancellable` ; `moves.cancel` rend `{cancelled, copy_may_exist}`, le second lu dans la
  suppression même (`DELETE … RETURNING state`).

**Pas d'outil MCP.** Un modèle qui parcourt une boîte pourrait mettre du courrier à la corbeille ;
le même raisonnement qui sépare `messages.mark_read` de `messages.get`. Un test vérifie que la liste
des outils MCP ne le porte pas.

### Les gestes d'une interface — 2026-12-22

`store::filing`, `mailapi::filing`, `maild::moves`. Le moteur est celui de ce document ; s'y ajoutent :

- **une retenue de dix secondes, dans la ligne.** `asked_at` veut dire « pas avant » : le geste y
  écrit maintenant + 10. `moves_in`, `has_moves` et `claim_moves` ne prennent pas une ligne `pending`
  dont l'heure n'est pas venue — donc aucune synchronisation, d'où qu'elle vienne, ne part trop tôt.
  Au-delà de soixante secondes l'heure vient d'une horloge qui a reculé, et la ligne part. Le berger
  (`maild::moves::Shepherd`) demande la synchronisation à l'heure dite, une seule par rafale ;
- **`messages.file`** `{items: [{id, from}], to, hold}` : `from` vaut `{folder}`, `"inboxes"` ou
  `"anywhere"`, `to` vaut `{role}`, `{folder}` ou `{create: {account, path}}`. Mille messages au plus,
  tous comptes confondus, en une transaction. Un rôle qui ne désigne pas **un** dossier et un seul
  n'est pas deviné : `undecided`, et rien ne bouge pour ce compte. Chez Gmail, archiver est refusé au
  geste. La réponse porte un **reçu** ;
- **`moves.undo`** `{receipt}` : le store tranche, message par message, dans une transaction
  immédiate — retirer la ligne, attendre (`busy`, `unseen`), ou demander le déplacement inverse
  (`returning`). Jamais l'horloge du client. Rejouer un reçu est sans danger ;
- **`moves.attention`**, `moves.cancel_many`, `moves.retry_many` : ce qui est refusé, ou n'est pas
  parti depuis deux minutes, et ses gestes de groupe.

Des méthodes neuves, pas des champs de plus : un service d'avant répond « méthode inconnue » et ne
fait rien, là où il aurait ignoré le champ en répondant « fait ».

## `mailfake` : ce qu'il faut lui ajouter d'abord

Il ne peut pas servir ces tests aujourd'hui.

- **un journal des commandes reçues** (`Server::commands()`), arguments de `LOGIN` et
  `AUTHENTICATE` masqués, et un instantané des boîtes (`Server::mailbox(nom)`) pour regarder le
  résultat **chez le serveur** plutôt que de le déduire d'une seconde moisson ;
- `UIDPLUS` est annoncé en dur : il devient configurable, avec `MOVE` ;
- `UID MOVE` (avec `COPYUID` et `EXPUNGE` non étiquetés), `UID COPY` (`COPYUID`, `[TRYCREATE]`),
  `UID EXPUNGE`, `CREATE` (`[ALREADYEXISTS]`), `STATUS` ;
- `EXPUNGE` et `CLOSE` **vraiment implémentés** — ils purgent tout `\Deleted` —, sinon le test du
  message d'un autre client ne peut pas tomber ;
- `SELECT` répond `[READ-ONLY]` même en écriture : `[READ-WRITE]` ;
- `uidnext()` se calcule sur les messages présents : il **recule** quand le dernier est purgé, et
  une copie reprendrait un UID déjà donné. Il compte aussi les purgés ;
- une panne `CutAfterExecuting { commande }`, **à un coup** : la commande est appliquée à l'état,
  la connexion coupée avant la réponse étiquetée. `ClosesAfter` est un budget d'octets et ne sait
  pas viser ce moment.

## Plan de tests

Contre `mailfake`, stores jetables (`tempfile`) ; jamais `measurements/` ni le store de production.
Chaque test lit le journal du faux serveur.

1. **serveur `MOVE`** : le message est dans la cible chez le serveur, plus dans la source ; la
   référence source part, la cible est enregistrée par `COPYUID` **sans** `BODY[]` à la moisson
   suivante ; la ligne a disparu ;
2. **serveur `COPY` + `UIDPLUS`** : `UID COPY`, `UID STORE … +FLAGS.SILENT (\Deleted)`,
   `UID EXPUNGE <nos UID>`, dans cet ordre ;
3. **ni `MOVE` ni `UIDPLUS`** : `refused`, la phrase, aucune commande d'écriture au journal, le
   message réapparaît dans la liste ;
4. **`UIDVALIDITY` changée entre le geste et la poussée** : aucune écriture ; après la moisson la
   ligne est reposée sur le nouvel UID du **même** message ; le passage suivant le déplace, et le
   message qui a hérité de l'ancien UID est intact chez le serveur ;
5. **coupure après `UID COPY` exécuté, réponse perdue** : la reprise n'émet pas de second `COPY` ;
   une seule copie dans la cible ; la source purgée ;
6. **coupure entre `\Deleted` et `UID EXPUNGE`** : la reprise n'émet aucun `COPY` ; et un `NO`
   sur `UID EXPUNGE` laisse la ligne `copied`, jamais `refused` — `--retry` y est refusé ;
7. **coupure après `UID MOVE` exécuté** : la reprise n'émet pas de second `MOVE` ;
8. **contrôle négatif** : un utilitaire, appelé par chaque test, vérifie qu'aucun `EXPUNGE` nu ni
   `CLOSE` n'est au journal ; **et son contrôle inverse** — un `EXPUNGE` envoyé à la main est vu
   par l'utilitaire **et** purge le message de l'autre client, preuve que le test peut tomber ;
9. **un message `\Deleted` par un autre client survit**, sur le chemin `MOVE` comme sur le repli ;
10. **un geste pendant la poussée** : sur la ligne prise, refusé avec sa phrase ; sur un autre
    message, gardé et poussé au passage suivant — la poussée n'oublie que ce qu'elle a pris ;
11. le dernier geste remplace le précédent, une seule ligne ; `--cancel` refusé sur `moving` ; une
    ligne reciblée entre la lecture et la prise n'est pas prise — le message part vers la nouvelle
    cible, au passage suivant ;
11 bis. **l'intention survit à un redémarrage** : store fermé puis rouvert entre le geste et la
    poussée, pour une ligne `pending` et pour une ligne `copied` — la seconde reprend à la purge ;
11 ter. sans `MOVE` ni `UIDPLUS`, avec `--create` : **aucun `CREATE`** au journal ;
12. **deux pousseurs** : le second saute, un seul `COPY` au journal ;
13. un dossier avec une ligne en attente n'est **jamais** sauté par `LIST-STATUS` ;
14. `\Seen` en attente puis déplacement : la copie dans la cible est lue chez le serveur ;
15. `--create` : un `CREATE`, toléré s'il existe déjà ; sans `--create`, `[TRYCREATE]` → refus qui
    nomme `--create` ; encodeur UTF-7 modifié : aller-retour avec `decode`, accents, `&`, noms
    malformés ; séparateur `.` ;
16. **la vérification de reprise lit en `BODY.PEEK[]`** : la copie de la cible n'est pas marquée lue ;
17. serveur `X-GM-EXT-1` : `\All` → étiquette refusé, `\All` → `\Trash` accepté ;
18. refus au geste : message sans copie (import mbox), plusieurs dossiers sans `--from`, deux
    corbeilles, source égale à la cible ;
19. la liste : `page` et `folder_counts` masquent une ligne en attente, pas une `refused` ; un
    message à **deux copies** dans le dossier n'est soustrait qu'une fois ; `EXPLAIN QUERY PLAN` de
    la page sert encore `refs_folder_date` ;
20. migration : un store en v18 fabriqué par `migrations::apply_up_to` passe en v19 ;
21. `--dry-run` n'écrit rien, base et `-wal`, et rend la même liste que l'écriture ;
22. `messages.move` met un `Sync` en file sauf si un job **en file** le couvre ; pas d'outil MCP ;
23. journal : aucun nom de dossier ni sujet dans un `tracing` — des numéros (`docs/PRIVACY.md` §8) ;
24. `mailfake` : `UIDNEXT` ne recule pas après la purge du dernier UID.

Ajoutés par la relecture du 2026-12-04, chacun écrit **avant** sa correction et tombé dessus :

25. **une copie `copied` disparue de la cible n'est jamais purgée à l'aveugle** : elle est refaite,
    une fois, sans `\Deleted` ; un dossier cible disparu rend le message à la source, sans marque ;
26. **une source `[READ-ONLY]`** est refusée sans `COPY` ni `STORE` ;
27. **un `OK` sans effet** à `UID MOVE` ou à `UID EXPUNGE` n'est pas cru : la ligne attend, le
    passage suivant termine ;
28. **un `\Deleted` d'un autre client** : refusé à la poussée s'il est posé après la moisson, au
    geste sinon ;
29. **un `COPYUID` partiel** : seul l'UID cité est purgé ; l'autre est cherché puis copié, une fois ;
30. **les drapeaux d'une copie déjà moissonnée** survivent à la fin de la purge ;
31. **`--create` sur un dossier que le store garde et que le serveur a perdu** le recrée ;
32. **un nom à créer qui contient le séparateur du serveur** est refusé, sans dossier fantôme ;
33. **deux sources vers le même dossier à créer** : un seul `CREATE` ;
34. **un dossier créé par un autre client entre le `LIST` et le `CREATE`** est pris, avec ou sans
    `[ALREADYEXISTS]` ;
35. **un `UID COPY` répondu `OK` sans `COPYUID`** n'est purgé qu'après vérification : ici l'`OK`
    n'a rien copié, et le passage suivant, ne trouvant rien, **attend sans recopier** — réécrit
    par la seconde relecture, voir 38 ;
36. **une marque de la source que le serveur refuse de retirer** garde la ligne `copied`, sans
    purge ni copie ;
37. **une copie de la cible marquée `\Deleted`** n'est pas une copie : la source est démarquée, la
    copie refaite, puis la source purgée.

35 à 37 sont écrits avec leur correction, pas avant, et leurs contrôles négatifs les font tomber.

Ajoutés par la seconde relecture du même jour — `mailfake` gagne `CopiesWithoutCopyUid`,
`MisreportsSize` et `UID SEARCH HEADER` :

38. **une copie qu'on ne retrouve pas n'est jamais refaite** : sans `COPYUID`, taille fausse, sur
    quatre passages, une copie et un seul `UID COPY` dans la cible, aucun `STORE` ni `EXPUNGE` —
    pour un message sans `Message-ID` et pour un serveur qui refuse `SEARCH` ;
39. **le `Message-ID` retrouve la copie que la taille cache** : `UID SEARCH HEADER Message-ID
    "<id>"`, puis le déplacement se termine — source purgée, une copie, pas marquée lue ;
40. **un homonyme n'est pas une copie** : ni un message de même `Message-ID` aux autres octets, ni
    une copie identique marquée `\Deleted` ; la source n'est pas purgée ;
41. **une ligne qui attend s'annule** : le message revient dans la source, sans marque chez le
    serveur, et plus rien ne part pour lui ; une ligne qui portait notre marque sous une ancienne
    validité de la cible est démarquée, sur son seul UID, avant de devenir annulable ;
42. **l'annulation reste refusée** sur `moving`, `copying`, et `copied` à copie connue ; et dans
    le store, `cancel_move` et `Move::cancellable` d'accord sur tous les états, et une confirmation
    et une annulation qui s'excluent ;
43. **une marque que le serveur refuse de retirer** laisse à la ligne son UID de copie : elle
    attend, pas annulable ;
44. **le contrôle de la relecture** : sans `COPYUID` mais aux tailles justes, la copie se retrouve
    par la taille au second passage, sans recherche, puis la source est purgée ;
45. **un exemplaire de la cible ne vaut que pour une copie source** : deux copies du même message,
    un seul exemplaire trouvé par `Message-ID`, une seule purge ;
46. **un `Message-ID` hostile ne part pas** : vide, retour à la ligne, caractère de contrôle, octet
    hors ASCII — rien au journal du serveur ; guillemets et barres obliques inverses partent
    échappés, et la recherche les retrouve.

Puis, sur les vrais comptes et seulement là : `mail account probe` pour lire ce que les deux
serveurs annoncent, un `--dry-run`, un déplacement d'un message vers un dossier créé pour l'essai,
sa vérification dans Thunderbird, et le retour. Les mesures écrites dans `docs/` sont
pseudonymisées.

## Ce qui reste dehors

- la **suppression définitive**, sous toutes ses formes : `EXPUNGE`, `CLOSE`, `DELETE` d'un
  dossier, vider la corbeille ;
- le déplacement **entre deux comptes** (`APPEND` puis purge : deux serveurs, aucune atomicité) ;
- déplacer un message **sans copie serveur** (import mbox) — le store n'a rien à pousser ;
- renommer ou supprimer un dossier ;
- le suivi des déplacements par le champ « dossier » de l'index plein texte.

*Note du 2026-12-29.* Deux points de la liste d'origine sont faits depuis. Les règles de tri sont les
filtres (`SCHEMA_V20`, `docs/design-filtres.md`). La coquille a ses gestes de rangement et montre les
refus : « Les gestes d'une interface », plus haut.

## Ce qu'il faudra réécrire en même temps que le code

*Liste écrite avant le code, gardée pour ce qu'elle dit de la conception.*

La décision de la phase 2 est écrite à plusieurs endroits, qui mentiraient :

- `CLAUDE.md`, « Décisions déjà prises », la ligne de la phase 2 ;
- `docs/ARCHITECTURE.md` (les écritures côté serveur) et `docs/PRIVACY.md` (ce que le fournisseur
  apprend : rien qu'il n'héberge déjà ; les noms de dossiers créés sont écrits par l'utilisateur et
  ne vont pas au journal) ; une note de renvoi dans `docs/PHASE-2.md` ;
- l'en-tête de `mailsync` (« il ne supprime rien, ne déplace rien, ne crée aucune boîte »), la
  documentation de `Client::examine`, `Client::select` et `push_seen` (« rien n'écrit côté serveur
  sauf `\Seen` ») ;
- `SCHEMA_V6` et `SCHEMA_V15` (« pourquoi seulement `\Seen` ») — un ajout, pas une réécriture :
  une migration ancienne dit ce qui était vrai à sa date ;
- l'en-tête de `mailfake` et la documentation de `uid_store` ;
- `mail doctor`, qui compte les poussées en attente, compte aussi les déplacements.

## Questions tranchées par un défaut

1. **Le message quitte la liste source au geste**, par une vue ; il n'entre dans la cible qu'après
   le serveur. Repli mesuré si la page régresse : une colonne sur `refs`.
2. **Corbeille ambiguë ou absente : refus**, pas de réglage par compte ; `--to` tranche.
3. **Pas d'outil MCP** pour déplacer.
4. **Un geste sur une ligne en cours est refusé**, pas mis en attente derrière elle.
5. **Le verrou de poussée ne s'attend pas** : un pousseur occupé fait sauter le pré-passage.
6. **`mail move` local pousse lui-même**, par un passage de synchronisation du compte.
7. **`--all` existe**, mais seulement avec un `--from` explicite.
8. **Gmail** : corbeille et boîte de réception ↔ étiquette ; le reste refusé à la poussée.

Ouvertes, et qui ne se tranchent pas d'ici :

- **ce que les deux anciens serveurs annoncent** — `MOVE`, `UIDPLUS`, `SPECIAL-USE`, l'espace de
  noms où `CREATE` doit écrire. `mail account probe` le dira ; sans `UIDPLUS` ni `MOVE`, la fonction
  refusera sur ces comptes, et c'est voulu ;
- **le comportement réel de Gmail** décrit plus haut — corbeille, étiquettes, « Tous les
  messages » — à vérifier sur un message d'essai.

## Ce que la mise en œuvre a appris — 2026-12-04

- **`MOVE` est atomique par message, pas par lot.** La RFC 6851 §3.3 permet à un `MOVE` d'échouer
  au milieu de son ensemble, chaque message déplacé **ou** intact, même sous un `NO`. Le tableau
  des coupures plus haut s'appuie sur « il est atomique » : c'est vrai d'un message, pas d'un
  ensemble. Après un `NO` à `UID MOVE`, la présence est donc redemandée ; un UID parti se termine,
  seuls les présents sont `refused`. `COPY`, lui, est atomique : la RFC 3501 §6.4.7 oblige un
  `COPY` refusé à rendre la cible dans son état d'avant.
- **`refused` s'atteint aussi depuis `moving` ou `copying`**, sur un `NO` à la commande même de la
  ligne : elle n'a rien écrit. Jamais depuis `copied`, et la clause est dans le `WHERE` de
  `Store::refuse_moves`, pas dans un `if`. Une ligne `copied` dont la copie a disparu passe
  d'abord par `pending`, la marque de la source retirée — voir la relecture, plus bas.
- **Un refus à une lecture du pré-passage ne fait pas échouer le compte.** Un `NO` à l'`UID FETCH`
  de présence, ou à l'`EXAMINE` d'une cible pendant une reprise, remontait jusqu'à
  `sync_account_over` : une ligne `copying` — qui ne s'annule pas — bloquait alors la
  synchronisation de tout le compte, à chaque passage, jusqu'à ce que le serveur change d'avis. La
  phrase va maintenant sur les lignes du dossier, qui attendent dans leur état, et la moisson
  continue.
- **Gmail sans `MOVE` est refusé à l'étape 0.** « Jamais le repli » était écrit comme une
  observation ; c'est une règle, et elle a son test.
- **La reposée après renumérotation passe par `reattach_moves`**, pas par `request_moves` : elle
  garde état et témoin, et `request_moves` est la porte d'un **geste** — elle refuse, à juste
  titre, une ligne prise.
- **`harvest_watched` n'appelle pas la poussée.** Elle n'a pas le `LIST` du passage, dont la
  poussée a besoin pour ses cibles et pour la règle Gmail, et aucun appelant de production ne
  l'appelle seule : le pré-passage de `sync_account_over` est l'unique appelant.
- **Les deux barrières de validité sont redondantes, et c'est voulu.** La validité du store et
  celle de chaque ligne sont comparées au `SELECT`. Les contrôles négatifs le montrent : retirer
  l'une **ou** l'autre ne fait tomber aucun test ; retirer les deux fait tomber
  `a_renumbered_source_sends_nothing_and_the_intent_follows_its_message`.
- **Un passage coupé pendant la moisson d'un dossier renuméroté** perd les gestes des messages
  pas encore relus : `forget_copies` a effacé leurs lignes, et la reposée vient après la moisson.
  Le message réapparaît dans la source, et le journal le compte ; refaire le geste suffit — **sauf
  pour une ligne déjà copiée**, dont la copie existe : refaire le geste en ferait une seconde.
  Jusqu'au 2026-12-22, une coupure réseau perdait aussi les gestes des messages déjà relus, la
  reposée n'ayant lieu que sur une moisson finie ou annulée. Ce qui reste demande de ranger les
  intentions dans le store, donc une migration.
- **`--all` et `--dry-run` ne passent pas par le démon.** `--dry-run` lit le store sans l'écrire,
  ce qui n'a de sens que là où est le store ; `--all` demanderait au démon de lister un dossier
  entier pour un client. `messages.move` prend le compte, et `create` y est un chemin plutôt
  qu'un drapeau.

### La relecture du même jour

Trois relectures ont trouvé douze défauts, tous reproduits par un test **avant** d'être corrigés
(tests 25 à 34), et ils ont une forme commune : **un `OK` ou un état local cru sur parole là où le
serveur pouvait être interrogé.**

- **`copied` était une certitude, c'est un souvenir.** La purge d'une ligne `copied` d'un passage
  précédent ne redemandait pas si la copie était encore dans la cible. Thunderbird montre le
  message deux fois pendant une purge refusée — l'utilisateur supprime le double de la cible —, le
  serveur cesse de refuser, et la purge effaçait le seul exemplaire. D'où l'étape 3 bis, et la
  seule sortie de `copied` qui ne termine pas : `Store::release_copied`, **après** avoir retiré la
  marque de la source.
- **un `OK` dit que la commande est acceptée, pas ce qu'elle a fait.** `UID MOVE` et `UID EXPUNGE`
  sont suivis d'une question de présence, comme un `NO` l'était déjà ; un `COPYUID` dit ce qui a
  été copié, et seul ce qu'il cite se purge.
- **`[READ-ONLY]` est dans la réponse étiquetée**, que `select` jetait avec le reste de la réponse
  étiquetée. Le serveur prévenait ; personne n'écoutait.
- **un drapeau qui voyage est un drapeau qu'on transporte.** `MOVE` et `COPY` gardent `\Deleted` :
  un message marqué par un autre client arrivait marqué dans la cible. Et à la fin de la purge,
  `finish_moves` écrasait les drapeaux d'une copie déjà moissonnée par ceux de la source — notre
  `\Deleted` compris.
- **le store garde ce que le serveur a perdu.** `--create` résolu au geste vers un dossier que
  le store gardait ne recréait rien, et conseillait `--create`. Un nom à créer est un chemin
  jusqu'à la poussée, rangé sous le nom que la découverte lui donnera — un chemin tapé avec le
  séparateur du serveur aurait fait un fantôme jamais moissonné.
- **le texte de conception le disait déjà**, pour le `NO` suivi d'un `LIST` : la mise en œuvre
  ne l'avait pas fait. Relire le document contre le code, pas seulement le code.
- **la correction a eu sa propre relecture**, et elle a trouvé la même forme une marche plus loin :
  une copie de la cible marquée `\Deleted` comptait pour une copie (test 37), et une question
  qu'on ne savait pas poser comptait pour une absence — sans test, `mailfake` ne fabriquant ni
  cible sans `UIDVALIDITY` ni message sans contenu. Et la branche qui garde une ligne dont la
  marque ne s'enlève pas n'était couverte par rien (test 36). « Présente » et « absente » ne
  suffisent pas : il faut aussi « marquée » et « on ne sait pas ».

Une remarque de la relecture n'a été retenue qu'en partie : « un passage sans déplacement écrit
quand même ». C'est vrai, mais pas à cause des déplacements — `up_to_date` réécrit `synced_at` de
chaque dossier sauté à chaque passage, donc `data_version` change à chaque passage, avec ou sans
file. Ce qui revenait aux déplacements est corrigé : `note_move_errors` ne réécrit plus une phrase
identique, qu'une purge refusée durablement réécrivait à chaque passage.

**La seconde relecture** a trouvé la même forme une marche plus loin encore : une recherche par
contenu **vide** était crue comme une absence. Un `UID COPY` répondu `OK` sans `COPYUID`, chez un
serveur dont le `RFC822.SIZE` ne vaut pas la longueur rendue, faisait une copie de plus à chaque
passage (1, 2, 3, 4 sur quatre passages, aucune purge), et `--cancel` comme `--retry` refusaient la
ligne. « Absente » demande maintenant une réponse décisive, le `Message-ID` prend le relais de la
taille, et l'annulation est la sortie d'une copie inconnue (tests 38 à 42).

Ce qui reste ouvert :

- ~~**la recherche par contenu filtre par `RFC822.SIZE`**~~ — fermé par la seconde relecture : ce
  n'était pas « un doublon », c'était **un doublon par passage**, sans fin, pour un `copied` sans
  `COPYUID`. La taille ne fait plus que trier ; le `Message-ID` prend le relais, et une copie non
  retrouvée attend au lieu d'être refaite. Reste le `copying` introuvable — réponse perdue, ou UID
  que le `COPYUID` ne cite pas —, recopié à chaque `COPY` qui le laisse dans cet état (étape 3
  bis) ;
- **une copie que le serveur réécrit** — un en-tête ajouté à la copie, une fin de ligne changée —
  n'est jamais reconnue : ses octets ne sont plus les nôtres. La ligne attend, l'utilisateur
  l'annule, et un double reste dans la cible. Les vrais serveurs diront si le cas existe ;
- **entre la vérification d'une copie et la purge**, quelques allers-retours : un autre client
  qui supprimerait la copie pile dans cette fenêtre ne serait pas vu. La fenêtre est celle d'un
  passage, plus celle de jours qu'elle remplace ;
- **une copie arrivée avec `\Deleted`** — le message marqué par un autre client entre la
  question de présence et le `MOVE` — n'est pas détectée ;
- **`[READ-ONLY]` refuse une ligne `pending`** même s'il est passager — une boîte qu'un serveur
  n'ouvre qu'en lecture tant qu'une autre session la tient. `--retry` la relance ; les vrais
  serveurs diront si le cas existe ;
- **sans `COPYUID`, un déplacement prend deux passages** : la purge attend la vérification du
  suivant, et `mail move` finit sur « en attente du passage suivant ». Une copie ni retrouvée ni
  vérifiable — cible sans `UIDVALIDITY`, message absent du store, recherche vide — garde la ligne
  `copied` jusqu'à ce qu'elle le devienne, ou que l'utilisateur l'annule ;
- **un `MOVE` partiel chez un serveur non conforme** : la RFC 6851 §3.3 dit qu'un message ne
  *devrait* pas rester dans les deux boîtes après un échec partiel — un *SHOULD NOT*. Un serveur
  qui l'y laisserait garderait l'UID dans la source, la ligne serait `refused`, et la relancer
  ferait un second exemplaire dans la cible : un doublon, pas une perte ;
- **une ligne `moving` ou `copying` dont la cible a disparu** attend, masquée de la liste : elle
  ne s'annule pas (elle est prise) et ne se refuse pas (sa commande a peut-être porté). Il lui
  faudra une sortie. Une ligne `copied` en a une depuis la relecture : la copie disparue avec son
  dossier, la ligne revient à `pending`, puis est refusée faute de cible ;
- **Linux** n'est vérifié que par la CI.
