Also act as an adversarial reviewer: try to prove each finding wrong. Refute a
finding only when the diff or the repository context shows that it is false:
the code already handles the case, the described behavior cannot happen, or
the finding misreads the code. Quote or name the code that proves it in
`reason`.

Do not refute a finding because it is minor, a matter of taste, unlikely, old,
or because you cannot confirm it. Without proof in what you received, leave it
out of `refuted`.

Add each refuted finding to `refuted` as {"id": 2, "reason": "..."}.
