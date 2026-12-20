use std::collections::VecDeque;

pub struct ReferenceQueue<T> {
    frames: VecDeque<T>,
    capacity: usize,
    waiting: bool,
}

impl<T> ReferenceQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
            waiting: false,
        }
    }
    pub fn push(&mut self, value: T, keyframe: bool, mut discard: impl FnMut(T)) -> bool {
        if keyframe || self.frames.len() == self.capacity {
            for old in self.frames.drain(..) {
                discard(old);
            }
            self.waiting = !keyframe;
            if self.waiting {
                discard(value);
                return true;
            }
        }
        if self.waiting {
            discard(value);
        } else {
            self.frames.push_back(value);
        }
        false
    }
    pub fn pop_front(&mut self) -> Option<T> {
        self.frames.pop_front()
    }
    pub fn clear(&mut self) {
        self.frames.clear();
        self.waiting = true;
    }
}

#[test]
fn broken_chains_wait_for_one_new_idr() {
    for capacity in [4, 8] {
        let mut q = ReferenceQueue::new(capacity);
        let mut dropped = vec![];
        for i in 0..=capacity + 1 {
            assert_eq!(q.push(i, i == 0, |x| dropped.push(x)), i == capacity);
        }
        assert_eq!(dropped, (0..=capacity + 1).collect::<Vec<_>>());
        assert_eq!(q.pop_front(), None);
        for i in 0..capacity {
            assert!(!q.push(i, i == 0, |_| {}));
        }
        assert!(!q.push(50, true, |_| {}));
        assert!(!q.push(51, false, |_| {}));
        assert_eq!(q.pop_front(), Some(50));
        assert_eq!(q.pop_front(), Some(51));
    }
}
