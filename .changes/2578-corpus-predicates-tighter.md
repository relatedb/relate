### Notes

- The bug corpus's B216 and B271 triggers now hold only when the injected bug can change behaviour (a label gain on a missing node; a cancelled token during a shortest-path hop batch), so a gate that never exercises that behaviour reads "reached, condition never held" instead of a false "reached and not caught".
