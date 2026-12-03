# Working on Mercury

Start with the [contributor guide](CONTRIBUTING.md) and find the owner of your change in the [maintainer map](docs/maintainer-map.md).

Documentation is part of the implementation. Update the current documentation and focused tests when you change a public contract, architecture boundary, persistent state, or recovery behavior. The [documentation procedure](docs/documentation-procedure.md) gives the local checks.

Keep desktop and gateway assembly above the engine and storage layers. Native messaging adapters use the gateway's messaging contract. See [architecture](docs/architecture.md#dependency-direction) before changing these boundaries.
