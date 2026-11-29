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

## Photos

- **Anything that shows a photo honours its orientation** (the EXIF Orientation tag), and turns it
  exactly once. Pixels decoded for display go through `img::load_from_memory`, the one place a
  photo's orientation is applied to its own pixels (from #7 on); a copy made from already-turned
  pixels carries no orientation tag, or it is turned twice. The one other place is the preview a
  camera embeds in a photo, which carries no tag of its own and is turned by the photo's in
  `web::thumbnails::upright_preview`. Orientation is `image::metadata::Orientation` throughout,
  applied with `DynamicImage::apply_orientation`, never a hand-written table. Why:
  [ADR 0004](docs/adr/0004-edit-photos-in-place.md) rotates photos by changing only the tag, so a
  path that ignores it shows an edited photo the wrong way up.

## Web app

- **The page stays one embedded file with no build step.** `assets/web/index.html` is plain
  HTML, CSS and JavaScript, included with `include_str!`; no framework, no bundler, nothing loaded
  from another origin. The Content-Security-Policy in `src/web/routes.rs` is what holds this at
  runtime, so a change that loosens it needs a reason in its commit message.
