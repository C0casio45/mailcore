//! Vérifie une migration de schéma **sur une copie du store réel**, chronomètre en main.
//!
//! ## Pourquoi ça ne peut pas se limiter à un test unitaire
//!
//! Les tests de `store::migrations` tournent sur une base en mémoire de trois lignes. Ils
//! prouvent que le schéma dit ce qu'on croit ; ils ne disent rien de ce que la migration coûte
//! sur 102 760 messages et 43 Mo d'index, ni de ce qu'elle abîme.
//!
//! Deux questions, et une seule façon honnête d'y répondre :
//!
//! - **combien de temps ?** `ALTER TABLE ADD COLUMN` est censé être en temps constant en
//!   SQLite moderne — mais « censé » n'est pas une mesure, et une migration qui réécrirait la
//!   table ferait attendre l'utilisateur sur 43 Mo ;
//! - **qu'est-ce qui a bougé ?** Les comptes de lignes sont relevés avant et après. Une
//!   migration qui perd une référence est une migration qui perd du courrier.
//!
//! ## Sur une copie, jamais sur l'original
//!
//! La commande copie la base et son journal vers un chemin qui **n'existe pas encore**, migre la
//! copie, et laisse l'original intact. C'est la règle 1 du `CLAUDE.md` appliquée à ce qui n'est pas
//! le profil Thunderbird — un store de mesure est cher à reconstruire, 240 s d'import.

use std::time::Instant;

use anyhow::{Context, Result, bail};
use camino::Utf8PathBuf;
use rusqlite::Connection;

/// Migre une copie de `db` et rend le relevé.
pub fn check(db: &Utf8PathBuf, work: &Utf8PathBuf) -> Result<()> {
    check_with(db, work, |conn| {
        mailcore::store::migrations::apply(conn).context("migration")
    })
}

/// [`check`], avec la migration en paramètre.
fn check_with(
    db: &Utf8PathBuf,
    work: &Utf8PathBuf,
    migrate: impl FnOnce(&Connection) -> Result<()>,
) -> Result<()> {
    anyhow::ensure!(db.exists(), "{db} n'existe pas");
    // Un fichier qui existe est peut-être l'original sous un autre nom — une casse, un `..` —, ou
    // le store de quelqu'un : la copie ne s'écrit que là où il n'y a rien.
    let journal = |of: &Utf8PathBuf| Utf8PathBuf::from(format!("{of}-wal"));
    anyhow::ensure!(
        !work.exists() && !journal(work).exists(),
        "{work} existe déjà : la copie demande un chemin neuf"
    );

    std::fs::create_dir_all(
        work.parent()
            .context("le chemin de travail n'a pas de parent")?,
    )
    .with_context(|| format!("création de {work}"))?;

    println!("Original    {db}");
    println!("Copie       {work}");

    let copied = Instant::now();
    let bytes = std::fs::copy(db.as_std_path(), work.as_std_path())
        .with_context(|| format!("copie de {db} vers {work}"))?;
    // Le journal avec : des validations peuvent n'être que là, voir `vectors::copy_index`.
    if journal(db).is_file() {
        std::fs::copy(journal(db).as_std_path(), journal(work).as_std_path())
            .with_context(|| format!("copie du journal de {db}"))?;
    }
    println!(
        "Copié       {:.1} Mo en {:.1} s",
        bytes as f64 / 1_048_576.0,
        copied.elapsed().as_secs_f64()
    );
    println!();

    // Ouverte sans les pragmas du store : ce qu'on mesure est la migration, pas le réglage
    // de SQLite. Les clés étrangères sont mises **avant** la migration, comme à l'ouverture
    // réelle, sinon une contrainte cassée passerait inaperçue ici et échouerait chez
    // l'utilisateur.
    let conn = Connection::open(work.as_std_path()).with_context(|| format!("ouverture {work}"))?;
    conn.pragma_update(None, "foreign_keys", true)
        .context("PRAGMA foreign_keys")?;

    let before = version(&conn)?;
    let witnesses_before = witnesses(&conn)?;
    println!(
        "Version     {before} → cible {}",
        mailcore::store::migrations::SCHEMA_VERSION
    );
    if before == mailcore::store::migrations::SCHEMA_VERSION {
        println!();
        println!("Déjà à jour : cette copie ne mesure rien. Repartir d'un store à l'ancienne");
        println!("version, ou il n'y a rien à vérifier.");
        return Ok(());
    }

    let at = Instant::now();
    migrate(&conn)?;
    let took = at.elapsed();

    let after = version(&conn)?;
    let witnesses_after = witnesses(&conn)?;

    println!();
    println!("Migration   {:.1} ms", took.as_secs_f64() * 1000.0);
    println!("Version     {after}");
    println!();

    println!("Lignes, avant → après, pour toute table qui existait avant");
    let mut lost = Vec::new();
    for (name, count) in &witnesses_before {
        let now = witnesses_after
            .iter()
            .find(|(it, _)| it == name)
            .map_or(0, |(_, it)| *it);
        let verdict = if now == *count { "" } else { "  ← A BOUGÉ" };
        println!("  {name:<18} {count:>9} → {now:>9}{verdict}");
        if now != *count {
            lost.push(name.clone());
        }
    }

    // `PRAGMA foreign_key_check` sur la base entière : une migration qui laisse une
    // référence orpheline est une migration qui casse le store plus tard, pas maintenant.
    let orphans = foreign_key_violations(&conn)?;
    println!();
    println!("Références orphelines  {orphans}");

    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .context("PRAGMA integrity_check")?;
    println!("Intégrité SQLite       {integrity}");

    println!();
    if !lost.is_empty() {
        bail!(
            "la migration a changé le nombre de lignes de : {}",
            lost.join(", ")
        );
    }
    if orphans > 0 {
        bail!("la migration laisse {orphans} référence(s) orpheline(s)");
    }
    if integrity != "ok" {
        bail!("intégrité SQLite : {integrity}");
    }
    println!("Verdict     passé — rien perdu, rien orphelin, intégrité intacte");
    Ok(())
}

/// `PRAGMA user_version`.
fn version(conn: &Connection) -> Result<u32> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("PRAGMA user_version")
}

/// Le nombre de lignes de chaque table de la base, sauf celles de SQLite.
///
/// Toutes, et pas une liste : une migration qui viderait `drafts` ou `outbox` perd aussi du
/// courrier, et une liste ne connaît pas la table ajoutée depuis.
fn witnesses(conn: &Connection) -> Result<Vec<(String, i64)>> {
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema
              WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
              ORDER BY name",
        )
        .and_then(|mut it| it.query_map([], |row| row.get(0))?.collect())
        .context("liste des tables")?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        // Un nom de table ne se paramètre pas : il est cité.
        let quoted = name.replace('"', "\"\"");
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM \"{quoted}\""), [], |row| {
                row.get(0)
            })
            .with_context(|| format!("comptage de {name}"))?;
        out.push((name, count));
    }
    Ok(out)
}

/// Le nombre de violations de clé étrangère dans toute la base.
fn foreign_key_violations(conn: &Connection) -> Result<usize> {
    let mut statement = conn
        .prepare("PRAGMA foreign_key_check")
        .context("PRAGMA foreign_key_check")?;
    let mut rows = statement.query([]).context("foreign_key_check")?;
    let mut count = 0;
    while rows
        .next()
        .context("lecture de foreign_key_check")?
        .is_some()
    {
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Une base d'avant, avec un brouillon qui ne vit **que dans le journal**.
    fn old_base(dir: &std::path::Path) -> (Utf8PathBuf, Connection) {
        let db = Utf8PathBuf::from_path_buf(dir.join("index.sqlite")).unwrap();
        let conn = Connection::open(db.as_std_path()).unwrap();
        mailcore::store::migrations::apply_up_to(&conn, 17).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS temoin (x);
             INSERT INTO accounts (kind, display_name) VALUES ('mbox', 'essai');
             INSERT INTO temoin VALUES (1), (2);",
        )
        .unwrap();
        (db, conn)
    }

    #[test]
    fn a_migration_that_empties_any_table_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let (db, open) = old_base(dir.path());
        let work = |name: &str| Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap();

        // Le contrôle inverse : la vraie migration passe, et voit ce que le journal porte.
        check(&db, &work("saine.sqlite")).unwrap();
        let copy = Connection::open(work("saine.sqlite").as_std_path()).unwrap();
        let rows: i64 = copy
            .query_row("SELECT COUNT(*) FROM temoin", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2, "le journal n'a pas été copié");

        let failed = check_with(&db, &work("videe.sqlite"), |conn| {
            mailcore::store::migrations::apply(conn)?;
            conn.execute("DELETE FROM temoin", [])?;
            Ok(())
        })
        .unwrap_err()
        .to_string();
        assert!(failed.contains("temoin"), "{failed}");
        drop(open);
    }

    #[test]
    fn an_existing_target_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (db, open) = old_base(dir.path());
        drop(open);
        let before = std::fs::read(db.as_std_path()).unwrap();
        assert!(check(&db, &db).is_err());
        assert!(std::fs::read(db.as_std_path()).unwrap() == before);
        // La base de quelqu'un d'autre : la copie l'écraserait.
        let other = db.parent().unwrap().join("autre.sqlite");
        std::fs::write(other.as_std_path(), b"a quelqu'un").unwrap();
        assert!(check(&db, &other).is_err());
        assert!(std::fs::read(other.as_std_path()).unwrap() == b"a quelqu'un");
    }
}
