use sharded_slab::Pool;

#[test]
fn claimed_slot_is_hidden_until_finished() {
    let pool = Pool::<Vec<u8>>::new();
    let key = pool.create_with(|item| item.push(1)).unwrap();
    let mut pending = pool.begin_clear(key).unwrap();
    assert!(pool.get(key).is_none());
    assert!(!pool.clear(key));
    assert!(pool.begin_clear(key).is_none());

    let other = pool.create_with(|item| item.push(2)).unwrap();
    pending.prepare(|item| assert_eq!(item, &[1]));
    pending.finish();
    let mut reused = pool.create().unwrap();
    assert!(reused.is_empty());
    assert_ne!(reused.key(), key);
    reused.push(3);
    drop(reused);
    assert!(pool.get(key).is_none());
    assert_eq!(pool.get(other).unwrap().as_slice(), &[2]);
}
