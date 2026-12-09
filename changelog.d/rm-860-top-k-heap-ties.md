### A sort with a limit leaves equal documents where mongod's top-k heap does

The Rust MongoDB server's sort with a limit kept documents whose sort keys
compare equal in the order they arrived. mongod's `TopKSorter` keeps its
best `k` in a heap (`std::make_heap`, `std::pop_heap`, `std::push_heap`,
then `std::sort_heap`), which reorders them; the server now runs the same
heap algorithms of the build's C++ library, in the sorter and in the plan's
placement of tied documents for `find`, `aggregate` and the streamed sort.

#### Fixed

- Fixes RM-860 (tests/backlog/test_rm_found_rm732.py::test_a_limited_sort_leaves_ties_as_mongods_top_k_heap_does)
- Fixes RM-1042 (tests/backlog/test_rm_found_rm915.py::test_a_collated_top_k_sort_leaves_ties_as_mongod): a collated sort with a limit, the same heap.
