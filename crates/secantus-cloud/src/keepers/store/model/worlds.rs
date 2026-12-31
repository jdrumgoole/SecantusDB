//! The worlds that are visited, and what was found in them.

use super::search::{search, Bounds};
use super::*;

/// Visit all of a world, and fail with the way to what is wrong. In one of
/// `every` it is also seen whether all can end well.
fn all_of(name: &str, every: u128) {
    let begun = Instant::now();
    let rules = worlds().into_iter().find(|w| w.name == name).unwrap();
    let bounds = Bounds {
        states: 200_000,
        every,
        order: 0,
    };
    match search(&rules, &bounds) {
        Ok(report) => {
            println!("{name}: {report:?} in {:?}", begun.elapsed());
            assert!(report.complete, "{name} is larger than it is meant to be");
        }
        Err(broken) => panic!("{name}: {broken}"),
    }
}

fn worlds() -> Vec<Rules> {
    let none = Left::default();
    let after = Left {
        gates: 2,
        writes: 1,
        die: 1,
        ..none
    };
    vec![
        Rules::new("two gateways", 3, after),
        Rules::new("two gateways, two segments", 3, Left { writes: 2, ..after }),
        Rules::new("a keeper stops", 3, Left { crash: 1, ..after }),
        Rules::new("a connection breaks", 3, Left { cut: 1, ..after }),
        Rules::new("a keeper is lost", 3, Left { lose: 1, ..after }),
        Rules::new("the store does not answer", 3, Left { err: 1, ..after }),
        Rules::new("a process ends", 3, Left { kill: 1, ..after }),
        Rules::new("it takes long", 3, Left { late: 1, ..after }),
        Rules {
            delays: true,
            ..Rules::new("answers take time", 3, after)
        },
        Rules {
            idle: true,
            ..Rules::new("time passes", 3, after)
        },
        Rules::new("one gateway ends", 3, Left { end: 1, ..after }),
        Rules::new("it is deleted", 3, Left { delete: 1, ..after }),
        Rules::new(
            "keepers change places",
            3,
            Left {
                crash: 2,
                swap: 1,
                ..after
            },
        ),
        Rules {
            given: vec![vec![0, 1, 2], vec![0, 1, 3]],
            ..Rules::new("one keeper for another", 4, after)
        },
        Rules {
            given: vec![vec![0, 1, 2], vec![0, 1, 2, 3, 4]],
            ..Rules::new("five after three", 5, after)
        },
        Rules {
            given: vec![vec![0, 1, 2, 3, 4], vec![0, 1, 2]],
            ..Rules::new("three after five", 5, after)
        },
        Rules {
            given: vec![vec![0, 1, 2], vec![0, 1, 3], vec![0, 3, 4]],
            ..Rules::new("two changes", 5, Left { gates: 3, ..after })
        },
        Rules {
            adopted: false,
            fine: true,
            ..Rules::new("one keeper, a new volume", 1, after)
        },
        Rules {
            adopted: false,
            fine: true,
            ..Rules::new(
                "a new volume, and no answer",
                1,
                Left {
                    err: 1,
                    late: 1,
                    kill: 1,
                    writes: 2,
                    ..after
                },
            )
        },
        Rules {
            adopted: false,
            fine: true,
            ..Rules::new(
                "a new volume, and three",
                1,
                Left {
                    gates: 3,
                    err: 1,
                    writes: 2,
                    ..none
                },
            )
        },
        Rules {
            fine: true,
            ..Rules::new(
                "none after keepers",
                1,
                Left {
                    end: 1,
                    plain: 1,
                    writes: 2,
                    die: 1,
                    ..after
                },
            )
        },
        Rules {
            adopted: false,
            fine: true,
            ..Rules::new(
                "none after keepers, a new volume",
                1,
                Left {
                    end: 1,
                    plain: 1,
                    writes: 3,
                    die: 1,
                    ..after
                },
            )
        },
        Rules::new(
            "none after keepers that were lost",
            3,
            Left {
                by_hand: 1,
                plain: 1,
                writes: 2,
                lose: 2,
                die: 2,
                ..after
            },
        ),
        Rules {
            given: vec![vec![0, 1, 2], vec![1, 2, 3], vec![0, 1, 2]],
            ..Rules::new("a keeper is back", 4, Left { gates: 3, ..after })
        },
        Rules {
            given: vec![vec![0, 1, 2], vec![1, 2, 3], vec![0, 1, 2]],
            at_once: true,
            alone: true,
            idle: true,
            ..Rules::new(
                "a keeper is back, at once",
                4,
                Left {
                    gates: 3,
                    die: 0,
                    ..after
                },
            )
        },
        Rules {
            given: vec![vec![0, 1, 2], vec![0, 1, 3], vec![0, 3, 4]],
            at_once: true,
            ..Rules::new(
                "two changes, at once",
                5,
                Left {
                    gates: 3,
                    writes: 2,
                    ..after
                },
            )
        },
        Rules {
            at_once: true,
            ..Rules::new(
                "four gateways, at once",
                3,
                Left {
                    gates: 4,
                    writes: 2,
                    ..after
                },
            )
        },
        Rules {
            given: vec![vec![0, 1, 2, 3, 4], vec![0, 1, 2]],
            idle: true,
            ..Rules::new("three after five, and time", 5, after)
        },
        Rules {
            given: vec![vec![0, 1, 2, 3, 4], vec![0, 1, 2], vec![0, 1, 2, 3, 4]],
            idle: true,
            ..Rules::new("five after three after five", 5, Left { gates: 3, ..after })
        },
        Rules {
            idle: true,
            ..Rules::new(
                "one gateway ends, and it takes long",
                3,
                Left {
                    end: 1,
                    late: 1,
                    ..after
                },
            )
        },
        Rules {
            given: vec![vec![0], vec![0], vec![1]],
            ..Rules::new(
                "a place that others had",
                2,
                Left {
                    gates: 4,
                    end: 2,
                    writes: 2,
                    ..none
                },
            )
        },
        Rules {
            given: vec![vec![0], vec![0], vec![1], vec![0]],
            at_once: true,
            ..Rules::new(
                "a place that others had, at once",
                2,
                Left {
                    gates: 4,
                    end: 2,
                    writes: 2,
                    ..none
                },
            )
        },
        Rules {
            home: vec![0, 0],
            ..Rules::new("two volumes", 3, Left { writes: 2, ..after })
        },
        Rules::new("three gateways", 3, Left { gates: 3, ..after }),
        Rules {
            adopted: false,
            fine: true,
            ..Rules::new(
                "none after keepers, twice",
                1,
                Left {
                    end: 2,
                    plain: 2,
                    writes: 3,
                    die: 1,
                    gates: 3,
                    ..none
                },
            )
        },
        Rules {
            home: vec![0, 1],
            gate_home: vec![0, 1],
            served: false,
            ..Rules::new("keepers of two stores", 1, after)
        },
        Rules {
            home: vec![0, 1],
            gate_home: vec![0, 1],
            served: false,
            ..Rules::new("three keepers of two stores", 3, after)
        },
    ]
}

#[test]
fn two_gateways() {
    all_of("two gateways", 20);
}

#[test]
fn the_store_does_not_answer() {
    all_of("the store does not answer", 200);
}

#[test]
fn one_gateway_ends() {
    all_of("one gateway ends", 200);
}

#[test]
fn one_keeper_for_another() {
    all_of("one keeper for another", 200);
}

#[test]
fn a_new_volume() {
    all_of("one keeper, a new volume", 1);
}

#[test]
fn none_after_keepers() {
    all_of("none after keepers", 20);
    all_of("none after keepers, a new volume", 50);
}

#[test]
fn keepers_of_two_stores() {
    all_of("keepers of two stores", 1);
    all_of("three keepers of two stores", 20);
}

/// `SECANTUS_MODEL="<name or all>/<states>/<every>[/<orders>]"`: which world, how
/// many states of it are visited, in one of how many it is seen whether all can
/// end well, and in how many orders it is begun if that is not all of it.
#[test]
#[ignore = "the larger worlds take minutes each, optimised; see tasks/plan-agent-cloud.md"]
fn chosen() {
    let which = std::env::var("SECANTUS_MODEL").unwrap_or("all/300000/200".into());
    let which: Vec<&str> = which.split('/').collect();
    let number = |i: usize| which.get(i).map_or(0, |n| n.parse::<u64>().unwrap());
    let mut wrong = Vec::new();
    for rules in worlds() {
        if which[0] != "all" && which[0] != rules.name {
            continue;
        }
        for order in number(3).min(1)..=number(3) {
            let begun = Instant::now();
            let bounds = Bounds {
                states: number(1) as usize,
                every: number(2) as u128,
                order,
            };
            match search(&rules, &bounds) {
                Ok(report) => {
                    let took = begun.elapsed();
                    println!("{} ({order}): {report:?} in {took:?}", rules.name);
                    if report.complete {
                        break;
                    }
                }
                Err(broken) => {
                    println!("{} ({order}): WRONG {broken}", rules.name);
                    wrong.push(rules.name);
                    break;
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}
