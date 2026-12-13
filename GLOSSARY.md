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
