use core::marker::PhantomData;
use core::{fmt, ptr};

/// An intrusive linked list
///
/// A clean room implementation of the one used in CS140e 2018 Winter
///
/// Thanks Sergio Benitez for his excellent work,
/// See [CS140e](https://cs140e.sergio.bz/) for more information
#[derive(Copy, Clone)]
pub struct LinkedList {
    head: *mut usize,
}

unsafe impl Send for LinkedList {}

impl LinkedList {
    /// Create a new LinkedList
    pub const fn new() -> LinkedList {
        LinkedList {
            head: ptr::null_mut(),
        }
    }

    /// Return `true` if the list is empty
    pub fn is_empty(&self) -> bool {
        self.head.is_null()
    }

    /// Push `item` to the front of the list
    ///
    /// # Safety
    ///
    /// `item` must be a valid, writable pointer, properly aligned for `usize` reads and writes.
    /// The caller must ensure that the pointed value can be used to store the next pointer for
    /// this intrusive linked list, and remains valid for as long as it is contained in the list.
    pub unsafe fn push(&mut self, item: *mut usize) {
        unsafe {
            *item = self.head as usize;
        }
        self.head = item;
    }

    /// Try to remove the first item in the list
    pub fn pop(&mut self) -> Option<*mut usize> {
        match self.is_empty() {
            true => None,
            false => {
                // Advance head pointer
                let item = self.head;
                self.head = unsafe { *item as *mut usize };
                Some(item)
            }
        }
    }

    /// Return an iterator over the items in the list
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            curr: self.head,
            list: PhantomData,
        }
    }

    /// Return an mutable iterator over the items in the list
    pub fn iter_mut(&mut self) -> IterMut<'_> {
        IterMut {
            prev: &mut self.head as *mut *mut usize as *mut usize,
            curr: self.head,
            list: PhantomData,
        }
    }
}

impl Default for LinkedList {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LinkedList {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// An iterator over the linked list
pub struct Iter<'a> {
    curr: *mut usize,
    list: PhantomData<&'a LinkedList>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = *mut usize;

    fn next(&mut self) -> Option<Self::Item> {
        if self.curr.is_null() {
            None
        } else {
            let item = self.curr;
            let next = unsafe { *item as *mut usize };
            self.curr = next;
            Some(item)
        }
    }
}

/// Represent a mutable node in `LinkedList`
pub struct ListNode {
    prev: *mut usize,
    curr: *mut usize,
}

impl ListNode {
    /// Remove the node from the list
    pub fn pop(self) -> *mut usize {
        // Skip the current one
        unsafe {
            *(self.prev) = *(self.curr);
        }
        self.curr
    }

    /// Returns the pointed address
    pub fn value(&self) -> *mut usize {
        self.curr
    }
}

/// A mutable iterator over the linked list
pub struct IterMut<'a> {
    list: PhantomData<&'a mut LinkedList>,
    prev: *mut usize,
    curr: *mut usize,
}

impl<'a> Iterator for IterMut<'a> {
    type Item = ListNode;

    fn next(&mut self) -> Option<Self::Item> {
        if self.curr.is_null() {
            None
        } else {
            let res = ListNode {
                prev: self.prev,
                curr: self.curr,
            };
            self.prev = self.curr;
            let next = unsafe { *self.curr as *mut usize };
            // Detect self-loop: if next points back to current, the
            // free list is corrupted. Panic with diagnostic info.
            if next == self.curr {
                panic!(
                    "buddy allocator: self-loop detected at {:p} (prev={:p})",
                    self.curr, self.prev
                );
            }
            self.curr = next;
            Some(res)
        }
    }
}

#[cfg(test)]
mod test {    
    #[test]
    fn test_linked_list() {
        let mut value1: usize = 0;
        let mut value2: usize = 0;
        let mut value3: usize = 0;
        let mut list = super::LinkedList::new();
        unsafe {
            list.push(&mut value1 as *mut usize);
            list.push(&mut value2 as *mut usize);
            list.push(&mut value3 as *mut usize);
        }

        // Test links
        assert_eq!(value3, &value2 as *const usize as usize);
        assert_eq!(value2, &value1 as *const usize as usize);
        assert_eq!(value1, 0);

        // Test iter
        let mut iter = list.iter();
        assert_eq!(iter.next(), Some(&mut value3 as *mut usize));
        assert_eq!(iter.next(), Some(&mut value2 as *mut usize));
        assert_eq!(iter.next(), Some(&mut value1 as *mut usize));
        assert_eq!(iter.next(), None);

        // Test iter_mut

        let mut iter_mut = list.iter_mut();
        assert_eq!(iter_mut.next().unwrap().pop(), &mut value3 as *mut usize);

        // Test pop
        assert_eq!(list.pop(), Some(&mut value2 as *mut usize));
        assert_eq!(list.pop(), Some(&mut value1 as *mut usize));
        assert_eq!(list.pop(), None);
    }
}