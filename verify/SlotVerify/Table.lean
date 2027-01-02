import SlotVerify.Spec

/-!
# The model's decisions, for the Swift to be compared with

`table.txt` is `text`: `Axioms.lean` checks it, and `theOwnerDecidesAsTheModelDoes` in `mac/Tests` writes the same lines
from the Swift and compares them with the same file. To write it after a change, in `verify/`:

    lake env lean --run SlotVerify/Table.lean > SlotVerify/table.txt
-/

namespace Slot.Table

def word {α} [Repr α] (a : α) : String := ((toString (repr a)).splitOn ".").getLast!

def yes (what : String) (b : Bool) : String := if b then what else "no " ++ what

def bits : List Bool := [false, true]

def lines : List String :=
  ([.starting, .ready, .saving, .ended].flatMap fun (s : Status) => [.answers, .save, .made, .runsOn, .lost].map fun (e : Event) =>
    s!"{word s}, {word e}: {((s.after e).map word).getD "refused"}\n")
  ++ (bits.flatMap fun h => bits.flatMap fun m => bits.map fun f =>
    s!"left: {yes "helper" h}, {yes "mark" m}, {yes "files" f}: {word (dealWith asDesigned h m f)}\n")
  ++ (bits.flatMap fun s => bits.flatMap fun a => bits.map fun h =>
    s!"other: {yes "same snapshot" s}, {yes "alive" a}, {yes "helper" h}: {word (mayStart asDesigned s a h)}\n")

def text : String := String.join lines

end Slot.Table

def main : IO Unit := IO.print Slot.Table.text
