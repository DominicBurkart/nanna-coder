# Several servers at once

Each agent session that uses MCP starts its own `mcp-serve`, and they can share
one state directory with no configuration:

- each server has its own queue file, so no task runs twice;
- leases, budgets and escalations are shared, so ceilings hold across servers;
- the message hub belongs to the first server, and the others run without
  message tools.

A server that exits leaves its queued tasks on disk. The next server to start
takes them over.

Next: [Budgets, escalations and messages](ch05-03-budgets-and-escalations.md)
