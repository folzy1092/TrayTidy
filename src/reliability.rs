// Platform-independent ordering: failed operations must not commit new state.
use std::collections::HashMap;
use std::hash::Hash;

pub fn save_before_apply<T: Clone, E>(
    current: &mut T,
    update: impl FnOnce(&mut T),
    save: impl FnOnce(&T) -> Result<(), E>,
) -> Result<(), E> {
    let mut next = current.clone();
    update(&mut next);
    save(&next)?;
    *current = next;
    Ok(())
}

pub fn restore_and_forget<K: Eq + Hash, V: Copy>(
    owned: &mut HashMap<K, V>,
    key: &K,
    still_hidden: bool,
    restore: impl FnOnce(V) -> bool,
) {
    if let Some(method) = owned.get(key).copied() {
        if !still_hidden || restore(method) {
            owned.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_save_does_not_apply_new_rule() {
        let mut wanted = vec!["before.exe"];
        let result = save_before_apply(&mut wanted, |rules| rules.push("new.exe"), |next| {
            assert_eq!(next.as_slice(), &["before.exe", "new.exe"]);
            Err("access denied")
        });
        assert_eq!(result, Err("access denied"));
        assert_eq!(wanted, vec!["before.exe"]);
    }

    #[test]
    fn successful_save_applies_new_rule() {
        let mut wanted = vec!["before.exe"];
        let mut on_disk = vec!["before.exe"];
        save_before_apply(&mut wanted, |rules| rules.push("new.exe"), |next| {
            on_disk = next.clone();
            Ok::<(), ()>(())
        }).unwrap();
        assert_eq!(wanted, on_disk);
        assert_eq!(wanted, vec!["before.exe", "new.exe"]);
    }

    #[test]
    fn failed_restore_is_retried_with_original_method() {
        for via_toolbar in [false, true] {
            let mut owned = HashMap::from([(1, via_toolbar)]);
            restore_and_forget(&mut owned, &1, true, |method| {
                assert_eq!(method, via_toolbar);
                false
            });
            assert_eq!(owned.get(&1), Some(&via_toolbar));
            restore_and_forget(&mut owned, &1, true, |method| {
                assert_eq!(method, via_toolbar);
                true
            });
            assert!(!owned.contains_key(&1));
        }
    }

    #[test]
    fn already_visible_or_untracked_does_not_call_restore() {
        let mut owned = HashMap::from([(1, false)]);
        restore_and_forget(&mut owned, &2, true, |_| panic!("not ours"));
        restore_and_forget(&mut owned, &1, false, |_| panic!("already visible"));
        assert!(owned.is_empty());
    }
}
