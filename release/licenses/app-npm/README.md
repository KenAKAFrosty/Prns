# PRNS Chat npm license evidence

`shipped-packages.json` lists, per platform, the `name@version` of every npm package
whose code or assets ship in the production Android or iOS bundle. The app workflow
exports both production Metro bundles, attributes each bundled module and asset to its
package in the locked production closure, and fails if a shipped package is missing
from the list (`./tools/prns run repo.app.inventory`). An entry that no longer ships
is reported but does not fail.

The in-app notices `applications/prns/app/assets/licenses/npm-android.txt` and
`npm-ios.txt` are generated from that list and the lockfiles only
(`./tools/prns run repo.app.licenses.generate`). Each entry selects its one archive in
`applications/package-lock.json` or `prns-js/package-lock.json`. The generator fetches
the registry archive, checks its SHA-512 integrity, and collects its license and notice
files and the license comments in its source files. Editing app or SDK source never
changes these files; adding a shipped package does.

`provenance.json` binds each fallback to an exact package, version and archive integrity.
These preserved texts cover packages whose archives omit a standalone license file. Most
fallbacks use the registry's exact published Git revision. `bplist-parser` and
`imurmurhash` reproduce complete license sections from their published READMEs. For
`boolbase`, the later maintainer license commit still declares 1.0.0 and its
implementation is byte-identical to the published archive. For `structured-headers`, the
first license commit still declares 0.4.1 and all six published TypeScript source files
match; `structured-source-comparison.json` keeps the file-by-file hashes. These are
source-equivalence findings, not claims that the original archives contained the later
license files.

The published `@ubjs/core` and `@ubjs/react-native` `0.31.0-6` archives omit their
standalone license file. Their registry `gitHead` identifies upstream revision
`3dd1cd1353750dc3bfbbf4bb4d4ccde26b0fbd2e`; the fallback preserves that revision's
exact `LICENSE` text and its link to the MPL 2.0 terms. The generated notices add the
corresponding-source instructions and the React Native runtime patch from
`tools/uniffi/runtime_notices.py`.

`embedded-sources.json` records third-party components copied inside a package archive
(for example React Navigation inside Expo Router) with their own license texts under
`texts/`. `jimp-compact-bundle.json` records the review of `jimp-compact`, whose
bundled dependencies are not fully reviewed; it is a build-time package and must not
appear in `shipped-packages.json` without that review.

Generation fails on any unresolved attribution, any license the repository policy in
`deny.toml` does not permit, and any MPL package without verified corresponding source.
No copyright holder or legal text is inferred.

`advisory-exceptions.json` records the npm advisories accepted for packages that are
installed for building or testing the app but are not in either production bundle,
each with its GHSA ID, package, severity and reason. The exceptions are proposed by the
contributor and pending maintainer review. `./tools/prns run repo.app.licenses.check`
audits the exact production closure and fails on an advisory without a matching
exception, and on an excepted advisory whose package is in `shipped-packages.json`.
Required peers are checked for the app's own packages and for shipped packages; a
locked package that no bundle contains never loads its peers.
