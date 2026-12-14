# Glossary

The language of barnraise. One term, one meaning. Words in **bold** inside a definition are defined here too.

## People and places

**Pool**
A group of **machines** that answer AI requests together behind one address. A pool has exactly one **owner**.

**Owner**
The person who starts a **pool**, invites **members**, creates **keys** and decides what the pool allows. The owner's own use is never limited.

**Member**
A person whose **machines** have joined a **pool**. A member is a person, not a computer. Each member has one **key**.
_Avoid_: agent (the name of the software a member runs), node, worker.

**Machine**
One computer that a **member** has joined to a **pool**. A member can have several machines. A machine serves **models** it has loaded.
_Avoid_: node, host, device.

**Guest key**
A **key** not linked to any **member**. It can send requests but never earns **points**.

**Own machine**
A **machine** that belongs to the **owner**. Requests can be kept on own machines only.

**Invite**
A one-time code the **owner** gives to a person so their **machine** can join the **pool**. It expires after one hour.

**Key**
The secret a person uses to send requests to a **pool**. Every request is counted against a key. Each **member** has exactly one key, and the **owner** can also create keys for people who share no machine.
_Avoid_: token (a token is a unit of text), API key in user-facing text.

## Work

**Model**
An AI model file a **machine** can run, for example `qwen3.5:4b`.

**Request**
One question sent to the **pool** with a **key**, answered by one **machine**.

**Token**
A unit of text in a request or an answer. Use, limits and **points** are all counted in tokens.

**Queue**
Requests waiting because no suitable **machine** is free. Requests with **queue priority** wait less.

**Placement**
The choice of which **machine** answers a **request**.

**Best fit**
The placement rule: among machines that can hold the model and finish in time, choose the smallest one whose expected finish is close to the fastest. A request does not need the biggest machine.

## Virtual pod

**Virtual pod**
The **pool** seen as one computer: one address, with the combined memory and models of all its **machines**.
_Avoid_: cluster, supercomputer.

**Pod card**
The summary of the **virtual pod** at the top of the owner's Pool tab: combined memory, models, waits and any **placement suggestions**.

**Placement suggestion**
A proposal from the **virtual pod** that a named **machine** should load a named **model**, because requests wait too long or no machine has that model. The **owner** approves it ("Load it") or hides it for 7 days ("Not now"). The pod never loads a model on its own.

**Shared hardware fact**
One fact about a **machine** (memory, chip, power source and so on) that its **member** has chosen to share with the pool. Each fact has its own switch.

## Points

**Points**
Credit earned when a **member's machines** serve tokens to other people, weighted by the size of the model. Points belong to the member's **key**. They buy **queue priority** and a higher **daily limit**. Points have no cash value, cannot be transferred, belong to one **pool**, and expire after 90 days unused. The **owner** can grant points or turn points off.

**Queue priority**
A larger share of turns in the **queue**, bought with **points**. Nobody is skipped forever: every request still has the same maximum wait.

**Daily limit**
The most tokens a **key** may use in one day. Points can raise it. The **owner** has none.

## Machine tuner

**Machine tuner**
The part of barnraise that fits a **machine** and the **pool** to the memory and speed they actually have. On one machine it sets the **parallel limit** and decides when a loaded **model** stays or goes. Across the pool it favours the machine with the most **spare capacity** and keeps popular models loaded. It uses only what each machine already reports about itself.
_Avoid_: optimizer, autoscaler, auto-tuning.

**Tuner mode**
The **member's** choice for one **machine**: **Off** (the tuner does nothing there), **Suggest** (it shows **advice** and changes nothing; the default), or **Auto** (it makes the small changes the tuner is allowed to make, and still shows what it did).

**Parallel limit**
The number of **requests** barnraise lets a **machine** work on at once. Never higher than the **owner ceiling**.
_Avoid_: max concurrent in user-facing text.

**Owner ceiling**
The most requests at once that the person who runs a **machine** allows, set by hand. The **parallel limit** can be lower than the ceiling, never higher. Other owner settings (pause, idle-only, schedule, model list) are also never overridden by the tuner.

**Advice**
A recommendation from the **machine tuner** that a person has to carry out themselves, for example "set the Ollama parallel setting to 2 and restart it". The tuner never changes settings that need a restart; it can only advise.

**Idle model**
A **model** that is loaded on a **machine** but has no **request** in progress there.

**Keep-alive**
How long an **idle model** stays loaded after its last **request**. The tuner can shorten it, lengthen it up to one hour, or end it at once ("unload") when memory is short.

**Spare capacity**
How much more work a **machine** could take right now: free request slots and memory not needed by what is loaded. **Placement** prefers machines with more of it, among machines that can finish in time.
