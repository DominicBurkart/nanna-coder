# Several servers at once

Each agent session that uses MCP starts its own `mcp-serve`, and they can share
one state directory with no configuration:

- each server has its own queue file, so servers do not run each other's tasks;
- leases, budgets and escalations are shared, so ceilings hold across servers;
- each server has its own message hub. No message crosses from one server to
  another.

A starting server takes the lowest free number, counting from 0. Server 0 keeps
its hub beside the queue file. Server 1 keeps its hub in `hub.server-1/`, and so
on.

A server that exits leaves its queued tasks on disk. The next server to start
takes them over.

`nanna health` reports only server 0's queue.

## Reading and resolving messages

`nanna hub sessions` and `nanna hub quarantine list` and `show` cover the hubs of
all servers, whether or not they are running. If two hubs know the same session,
`sessions` shows the newer copy.

`nanna hub quarantine drop` works once the server holding the message has exited.
The other servers can keep running.

`nanna hub quarantine release` works only for messages held by server 0, while
server 0 is stopped. For any other server it is refused and the message stays
held, because a release is delivered when the recipient next reads from that
hub, and the task may have moved to another one by then. Drop it instead.

`list` and `show` do not say which server holds a message. If `release` answers
that the message is in the hub of a second or later server, drop it.

## Restarts

A restarted server sees its old messages only if it takes the same number again.
If it starts before the old process has exited, it gets another number.

When a lower-numbered server takes over another's task, the task does not get the
messages that were waiting for it. They stay on disk in the old hub, and the task does not
receive them even if a later server with that number opens the hub again.

Next: [Budgets, escalations and messages](ch05-03-budgets-and-escalations.md)
