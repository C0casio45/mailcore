# mailcore

Un client mail natif, rapide et AI-native, écrit en Rust.

> Statut : utilisable au quotidien par son auteur, sous Windows. Ni installeur, ni version publiée :
> il se compile depuis les sources. Lecture, recherche, envoi, rangement et filtres marchent sur de
> vrais comptes IMAP ; ce qui a été mesuré, et ce qui a échoué, est dans `docs/PHASE-1.md` à
> `docs/PHASE-4.md`.

## Pourquoi

Les clients mail existants stockent un fichier plat par dossier. Sur un compte Gmail
réel, ça veut dire que le même message est stocké jusqu'à quatre fois — dans `INBOX`,
`Tous les messages`, `Messages envoyés` et `Important` — et que compacter un dossier
signifie réécrire un fichier de plusieurs gigaoctets en synchrone.

mailcore traite un message comme une donnée immuable adressée par son contenu. Les
dossiers et labels sont des références. La duplication devient impossible par
construction, et le compactage n'existe plus.

Voir [`docs/VISION.md`](docs/VISION.md).

## Ce que l'application sait faire

- **Recevoir** : plusieurs comptes IMAP, par mot de passe ou OAuth2 (Google, Microsoft). Le courrier
  arrive sans qu'on demande. Un profil Thunderbird s'importe aussi, sans rien y écrire.
- **Lire** : les messages mis en page, avec leurs images jointes, ou en texte seul. Les fils et les
  invitations sont lus. Un lien montre où il va avant de s'ouvrir. **Aucune image distante n'est
  chargée.**
- **Pièces jointes** : vignettes, aperçu des images, des textes et des pages HTML, enregistrement.
- **Chercher** : dans les messages et le texte des PDF joints, malgré un accent oublié ou un pluriel.
  Avec un modèle installé sur la machine, la recherche se fait aussi par le sens.
- **Écrire** : réponse, transfert, pièces, brouillons, signature par compte, adresses complétées.
  Un envoi s'annule pendant dix secondes. Une copie va dans « Envoyés ».
- **Ranger** : archiver, corbeille, déplacer, un message ou plusieurs, avec annulation. Le rangement
  est fait chez le serveur.
- **Filtrer** : des règles rangent le courrier qui arrive. Elles déplacent, et rien d'autre.
- **Ouvrir la boîte à un modèle de langage** : un serveur MCP, qui ne fait que lire.

## Essayer

Il faut Rust — `rust-toolchain.toml` fixe la version — et un compilateur C. Sous Linux,
l'application demande en plus des bibliothèques graphiques : la liste est dans
`.github/workflows/ci.yml`.

```
cargo run --release --package mail-shell
```

Puis « Paramètres », « Comptes », « Ajouter un compte… ». Si Thunderbird est installé, ses réglages
sont proposés ; le mot de passe, lui, se tape. Il va dans le trousseau du système.

Le reste — la ligne de commande, le démon sur une autre machine, le serveur MCP, le modèle de
recherche, les variables d'environnement — est dans [`docs/UTILISATION.md`](docs/UTILISATION.md).

## Limites connues

- **Windows d'abord.** Les tests tournent aussi sous Linux. macOS n'est pas essayé : les messages n'y
  seraient pas mis en page et les PDF n'y seraient pas lus, faute de pouvoir borner la mémoire des
  processus qui le font.
- **Rien ne s'efface définitivement** : « supprimer » met à la corbeille, que mailcore ne vide pas.
- **Pas d'archivage chez Gmail** pour l'instant, et pas de déplacement d'un compte à l'autre.
- **Les images distantes ne se chargent pas**, même sur demande.
- **Le corps d'un message s'écrit en texte.** Seule la signature a du style.
- **Les brouillons restent dans mailcore** : ils ne vont pas chez le fournisseur.
- **Une invitation se lit, sans réponse possible.** Il n'y a pas de calendrier.
- **La recherche par le sens est faible sur les synonymes français** : deux objectifs de la phase 4 ne
  sont pas atteints.
- L'interface est en français seulement.

## Les documents

| Pour | Lire |
|---|---|
| se servir de `mail`, de `maild` et du serveur MCP | [`docs/UTILISATION.md`](docs/UTILISATION.md) |
| comprendre le projet | [`docs/VISION.md`](docs/VISION.md) |
| comprendre le code | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) |
| savoir ce qui sort de la machine, et ce qui n'en sort pas | [`docs/PRIVACY.md`](docs/PRIVACY.md) |
| savoir pourquoi c'est fait ainsi | `docs/design-*.md` |
| relire ce qui a été mesuré, à sa date | `docs/PHASE-1.md` à `docs/PHASE-4.md` |

## Licence

MIT OR Apache-2.0, comme le déclare `Cargo.toml`.
