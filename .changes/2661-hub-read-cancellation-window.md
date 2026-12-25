### Notes

- A new test cancels a shortest-path statement at a fixed point of a hub read and checks it stops within one sampling window plus one batch of relationships, through the executor's poll-gap counter (`test-hooks`, compiled out of every shipped build). It would have caught the skipped cancellation tick in the hop reader.
