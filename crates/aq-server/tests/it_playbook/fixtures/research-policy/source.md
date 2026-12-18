# Research loop: make the parser faster

This policy runs the research loop of project
11111111-1111-4111-8111-111111111111. A round that starts for any other
project does nothing.

Direction: find changes that make the parser faster on the benchmark in
`bench/parse.rs`. Higher scores are better: a score is the speed-up over
main, so 1.25 means 25% faster.

Each round has three stages. Every stage is one batch of tasks.

1. Plan. One task reads the code and the earlier rounds and lists up to 20
   ideas to try. It has an hour; I wait for it 65 minutes.
2. Run. One task tries each idea, at most 20 of them, and one more task
   scores each result. The run stage has 30 minutes; I wait for it 35
   minutes. If the stage runs out of time, the unfinished runs are
   cancelled and the runs that finished still count.
3. Review. If any run was scored this round, one task starts from the best
   run, explains why it helped, and may propose a better version of this
   policy. It has an hour; I wait for it 65 minutes. A proposed policy is
   submitted as this document's next revision; if it cannot be submitted,
   go on with this one.

Stop the loop when a run scores 2.0 or more, or after three rounds in a row
without a better score than the loop's best. Otherwise start the next round
after the review, or right after the run stage when nothing was scored.

If a stage cannot start, or does not answer in time, stop the loop and say
which stage it was.
