# Coding standards

Judgement calls the reviewer applies to a diff. Anything a tool can check belongs in `make check`
instead; rustfmt and clippy already run there and in CI.

## Tests

- **A test helper builds the component the way `src/lib.rs` wires it.** The composition root is
  what runs on the frame, so a helper that leaves out a collaborator the frame always has (the
  mirror's renderer, say) tests a configuration that never ships. A test that needs a narrower
  setup says so in its name. Why: a cold-start fix once passed against a mirror with no renderer
  while the real one still scaled the first photo before showing it.
- **A struct built in many tests is built through one shared builder** (`DirEntry::file(name)`,
  then struct-update syntax for the field the test cares about). Adding a field is then a one-line
  change, not an edit at every literal.
- **A test that asserts something did not happen proves it could have.** Under the mock clock a
  whole test's time can pass in microseconds, before the fetcher has decoded the next photo, so
  "no photo was shown" holds whether the feature works or not. Slideshow-loop tests hold the clock
  still until the next photo is ready (`Settle` in `src/lib.rs`), and the change shows the test
  failing before the code that makes it pass. Why: the pause test passed with pausing not
  implemented at all.
