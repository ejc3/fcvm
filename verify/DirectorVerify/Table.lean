import DirectorVerify.Spec

/-!
# The director's decisions, for the Rust to be compared with

`text` is what `decide` makes of every pair of small answers. `table.fnv` holds its number of lines
and its FNV-1a digest. `Axioms.lean` checks that they are this text's, and
`the_director_decides_as_the_model_does` in `fleet/moves/src/plan.rs` writes the same text from the
Rust and checks it against the same file. To see the lines after a change:

    lake env lean --run DirectorVerify/Table.lean

A line is `A B; tried prefer: decision`. An answer is `-`, or `vm busy base` as 0 or 1 and the
snapshots. `tried` has each snapshot with its host.
-/

namespace Director.Table

def bit (b : Bool) : String := if b then "1" else "0"

def found : List (Option Found) :=
  none :: ([false, true].flatMap fun vm => [false, true].flatMap fun busy =>
    [false, true].flatMap fun base => [[], [1], [2], [1, 2], [2, 1]].map fun saved =>
      some { vm, busy, base, saved })

def tried : List (List (Nat × Bool)) :=
  let all := [(1, false), (1, true), (2, false), (2, true)]
  (List.range 16).map fun n => (all.zipIdx.filter fun (_, i) => n.testBit i).map (·.1)

def host (h : Bool) : String := if h then "b" else "a"

def key : Option Found → String
  | none => "-"
  | some f => s!"{bit f.vm}{bit f.busy}{bit f.base}{String.join (f.saved.map toString)}"

def answer : Decision → String
  | .here h => s!"here {host h}"
  | .wait => "wait"
  | .restore tag h => s!"restore {tag} {host h}"
  | .anew h => s!"anew {host h}"

def lines : List String :=
  found.flatMap fun a => found.flatMap fun b => tried.flatMap fun spent =>
  [false, true].map fun prefer =>
  let d := decide (fun h => if h then b else a) spent prefer
  let spent := String.join (spent.map fun (tag, h) => s!"{tag}{host h}")
  s!"{key a} {key b}; {spent} {host prefer}: {answer d}\n"

def text : String := String.join lines

/-- What `table.fnv` holds: lines and 64-bit FNV-1a of `text`. -/
def digest : String :=
  let t := text
  let hash : UInt64 := t.toUTF8.foldl (init := 0xcbf29ce484222325) fun h b =>
    (h ^^^ b.toUInt64) * 0x100000001b3
  s!"{t.toList.count '\n'} {hash.toNat}\n"

end Director.Table

def main (args : List String) : IO Unit :=
  IO.print (if args.isEmpty then Director.Table.text else Director.Table.digest)
