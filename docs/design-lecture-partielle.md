# Retrouver un message lu en partie — conception

**Statut : conception du 2026-12-23, pas codée. Elle demande une migration, donc la version 22 du
schéma.** Ce qui existe déjà : `mailcore::mime` lit en partie un message trop coûteux
(`docs/PRIVACY.md` §5), et le journal le dit avec le **numéro interne** du message, sa taille et ce qui
s'est ouvert. Jamais une adresse, un objet ni un `Message-ID`.

## Ce qui manque

Le numéro au journal suffit pour chercher un message à la main. Il ne suffit pas pour le relire :

- l'index, les vecteurs, les PDF lus et le trombone de la liste gardent ce que la lecture partielle a
  donné. Leurs drapeaux disent « fait », et une version corrigée ne reprend donc rien ;
- l'écran montre le message sans dire qu'il en manque une partie.

## Une limite gardée exprès

`mail-parser` ne reçoit jamais des octets que le parcours n'a pas acceptés tels quels. Rendre à une copie
les octets d'un champ coupé, pour la relire quand la coupure ne touchait qu'un texte, redonnait au message
piégé tout son coût : l'analyseur jette sans le dire des en-têtes qui n'ont pas de fin, et rien ne les
distingue alors d'un texte. Une coupure reste donc faite. Le cas perdu est une pièce qui cite une frontière
connue suivie d'un champ de plus d'un mébioctet : trois octets y sont faux, et la source est intacte. Une
version corrigée ne relirait pas ce message autrement.

## Ce que la version 22 ajouterait

Une colonne sur `messages` :

| valeur de `partial_rev` | sens |
|---|---|
| `NULL` | lu en entier |
| `n` | lu en partie par la révision `n` du lecteur |

Et une constante, `mime::REVISION`, augmentée à chaque correction qui ouvre plus qu'avant. Quatre règles :

- **`mime` rend le fait, il ne l'écrit pas.** `parse_stored` dirait si la lecture est partielle, avec la
  même règle que l'avertissement d'aujourd'hui ; la passe d'index l'écrit **dans la transaction qui marque
  le message indexé**. Une seule passe l'écrit : deux écrivains se contrediraient ;
- **à l'ouverture du store, `partial_rev < REVISION` remet le travail à faire** : index, vecteurs et
  pièces PDF, par leurs drapeaux existants, et le trombone recalculé par la passe d'index. C'est une passe
  de fond, sans geste, puisqu'elle n'efface rien. Un message encore partiel après elle reçoit la révision
  courante : il n'est donc relu qu'une fois par révision ;
- **le carnet n'est pas remis à faire message par message** : il additionne, et compterait deux fois. Seule
  une correction qui touche les champs d'adresses demande `contacts::rebuild` ;
- **les messages déjà rangés n'ont pas de réponse** : le fait n'a pas été gardé. La migration donne `0` à
  ceux de plus de 64 Kio, et `NULL` aux autres : ils sont relus une fois. Ce seuil est à **mesurer** avant
  de l'écrire, comme la durée de cette relecture sur le corpus.

L'écran aurait alors sa phrase : « Ce message n'est affiché qu'en partie ; sa source est entière. » Elle
se compose à un seul endroit, comme celles de la recherche par le sens.

## Ce que les tests devront montrer

- un message partiel sous la révision 1 est relu sous la révision 2, et une seule fois ;
- un message lu en entier n'est jamais remis à faire — le contrôle inverse ;
- une coupure entre l'index validé et le marquage relit, sans rien perdre ;
- un store de la version 21 migre sans rien lire pendant la migration.
