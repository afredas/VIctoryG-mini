//! One record per completed host pipeline request, including bypasses and refusals.
use std::time::Instant;

#[derive(Copy, Clone, Debug)]
pub(crate) enum Stage {
    Graphics,
    Compute,
    Mesh,
}

#[derive(Copy, Clone, Default, Debug)]
pub(super) struct Totals {
    pub bypass: u64,
    pub loaded: u64,
    pub load_refused: u64,
    pub created: u64,
    pub create_refused: u64,
    pub stored: u64,
    pub store_refused: u64,
    pub load_ns: u64,
    pub create_ns: u64,
    pub store_ns: u64,
}

impl Totals {
    pub fn add(&mut self, r: Self) {
        self.bypass += r.bypass;
        self.loaded += r.loaded;
        self.load_refused += r.load_refused;
        self.created += r.created;
        self.create_refused += r.create_refused;
        self.stored += r.stored;
        self.store_refused += r.store_refused;
        self.load_ns += r.load_ns;
        self.create_ns += r.create_ns;
        self.store_ns += r.store_ns;
    }
}

pub(super) fn resolve<L, T, E>(
    library: Option<&L>,
    load: impl FnOnce(&L) -> Result<T, E>,
    create: impl FnOnce(Option<&E>) -> Result<T, E>,
    store: impl FnOnce(&L, &T) -> bool,
) -> (Result<T, E>, Totals) {
    let mut counts = Totals::default();
    let miss = if let Some(library) = library {
        let start = Instant::now();
        let result = load(library);
        counts.load_ns = start.elapsed().as_nanos() as u64;
        match result {
            Ok(pso) => {
                counts.loaded = 1;
                return (Ok(pso), counts);
            }
            Err(error) => {
                counts.load_refused = 1;
                Some(error)
            }
        }
    } else {
        counts.bypass = 1;
        None
    };
    let start = Instant::now();
    let result = create(miss.as_ref());
    counts.create_ns = start.elapsed().as_nanos() as u64;
    match &result {
        Ok(pso) => {
            counts.created = 1;
            if let Some(library) = library {
                let start = Instant::now();
                if store(library, pso) {
                    counts.stored = 1;
                } else {
                    counts.store_refused = 1;
                }
                counts.store_ns = start.elapsed().as_nanos() as u64;
            }
        }
        Err(_) => counts.create_refused = 1,
    }
    (result, counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_route_preserves_the_result_and_accounts_for_each_call() {
        let mut total = Totals::default();
        for named in [false, true] {
            for hit in [false, true] {
                for accepted in [false, true] {
                    for stored in [false, true] {
                        let (pso, r) = resolve(
                            named.then_some(&()),
                            |_| {
                                assert!(named);
                                if hit { Ok(11) } else { Err("load") }
                            },
                            |miss| {
                                assert!(!named || !hit);
                                assert_eq!(miss.copied(), named.then_some("load"));
                                if accepted { Ok(22) } else { Err("create") }
                            },
                            |_, p| {
                                assert!(named && !hit && accepted);
                                assert_eq!(*p, 22);
                                stored
                            },
                        );
                        assert_eq!(
                            pso,
                            if named && hit {
                                Ok(11)
                            } else if accepted {
                                Ok(22)
                            } else {
                                Err("create")
                            }
                        );
                        assert_eq!(r.bypass + r.load_refused + r.loaded, 1);
                        assert_eq!(r.bypass + r.load_refused, r.created + r.create_refused);
                        assert_eq!(
                            r.stored + r.store_refused,
                            u64::from(named && !hit && accepted)
                        );
                        total.add(r);
                    }
                }
            }
        }
        assert_eq!(
            (
                total.bypass,
                total.loaded,
                total.load_refused,
                total.created,
                total.create_refused,
                total.stored,
                total.store_refused
            ),
            (8, 4, 4, 6, 6, 1, 1)
        );
    }
}
