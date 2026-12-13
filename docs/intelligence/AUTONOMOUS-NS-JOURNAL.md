
### Complete named tables

count, sum and join compile to the existing scoped lookup over named entities, optionally at an exact revision with up to four conjunctive field equalities. Numeric columns require unsigned canonical decimal, no unit coercion. Reject incomplete, ambiguous and overflowing inputs. Join is a bounded self equijoin, each unordered pair once. The proposal checker cannot select paths or widen a lookup. Six typed tests and strict Clippy passed on MSRV. Next run the isolated typed_oracle example against local model output and retain raw proposals separately.
