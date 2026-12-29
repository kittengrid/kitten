use kitten::node::{Node, ReserveError, Resources};
use std::{sync::Barrier, thread};
use uuid::Uuid;

const TOTAL: Resources = Resources {
    cpu: 8,
    memory: 8192,
};

#[test]
fn limits_default_independently_and_cannot_exceed_detection() {
    assert!(Resources::detect().unwrap().usable());
    assert_eq!(Node::new(TOTAL, None, None).unwrap().available(), TOTAL);
    assert_eq!(
        Node::new(TOTAL, Some(2), None).unwrap().available(),
        Resources { cpu: 2, ..TOTAL }
    );
    assert_eq!(
        Node::new(TOTAL, None, Some(2048)).unwrap().available(),
        Resources {
            memory: 2048,
            ..TOTAL
        }
    );
    for (cpu, memory) in [(0, 1), (1, 0), (9, 1), (1, 8193)] {
        assert!(Node::new(TOTAL, Some(cpu), Some(memory)).is_err());
    }
}

#[test]
fn failed_requests_do_not_change_capacity_and_release_is_idempotent() {
    let node = Node::new(TOTAL, Some(4), Some(4096)).unwrap();
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    let allocation = Resources {
        cpu: 3,
        memory: 1024,
    };
    node.reserve(first, allocation).unwrap();
    assert_eq!(
        node.reserve(first, allocation),
        Err(ReserveError::Duplicate)
    );
    assert_eq!(
        node.reserve(second, Resources { cpu: 0, memory: 1 }),
        Err(ReserveError::Empty)
    );
    for (cpu, memory) in [(2, 1), (1, 3073)] {
        assert_eq!(
            node.reserve(second, Resources { cpu, memory }),
            Err(ReserveError::Insufficient)
        );
    }
    assert_eq!(
        node.available(),
        Resources {
            cpu: 1,
            memory: 3072
        }
    );
    assert_eq!(node.release(first), Some(allocation));
    assert_eq!(node.release(first), None);
    assert_eq!(node.available(), node.allocatable());
}

#[test]
fn concurrent_requests_cannot_overcommit() {
    let node = Node::new(TOTAL, Some(2), None).unwrap();
    let barrier = Barrier::new(8);
    let accepted = thread::scope(|s| {
        let workers: Vec<_> = (1..=8)
            .map(|id| {
                let (node, barrier) = (&node, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    node.reserve(Uuid::from_u128(id), Resources { cpu: 1, memory: 32 })
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .filter(Result::is_ok)
            .count()
    });
    assert_eq!(accepted, 2);
    assert_eq!(
        node.available(),
        Resources {
            cpu: 0,
            memory: 8128
        }
    );
}
