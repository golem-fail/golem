## Frameworks the scaffold supports
<!-- summary: The templates golem install-script writes, one per framework -->

`golem install-script` has a template for each of these frameworks. `golem install-script --print <framework>` writes one to stdout. A script is plain bash. Put your changes in its `golem:config` block, so [`--upgrade`](#upgrading-a-script) keeps them; golem still runs a script changed elsewhere. For another framework, write the script by hand, to the [script contract](#script-contract).
