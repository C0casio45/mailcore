//! La barrière du journal, montée pour `tracing-subscriber`. La règle est `mailcore::journal`, que la
//! commande `mail` pose aussi.

use tracing::Metadata;
use tracing_subscriber::filter::FilterFn;

/// La barrière, à poser **en dernier** sur l'abonné : elle vaut alors pour toutes ses sorties.
#[must_use]
pub fn barrier() -> FilterFn {
    FilterFn::new(mailcore::journal::admits as fn(&Metadata<'_>) -> bool)
}
