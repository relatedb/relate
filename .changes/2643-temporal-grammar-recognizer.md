### Notes

- A generated test now reads every temporal literal twice, once through the engine's parser and once through an independent recognizer of the manual's and ISO 8601's grammar; the two must agree on accept or reject and on the parsed fields. It catches a parser that accepts too much (an unsigned year past four digits) which a render-and-parse round trip cannot.
