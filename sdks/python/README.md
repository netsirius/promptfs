# promptfs

Git-managed prompts, rendered in your own process by the PromptFS core.

```sh
pip install promptfs
```

The bundle is a file your CI builds from the prompt repository; no PromptFS server is needed:

```sh
promptfs bundle --env production --out promptfs.bundle.json
```

```python
from promptfs import Client

client = Client("promptfs.bundle.json")
p = client.render_messages("support/classifier", user_input=msg)
p.messages, p.model, p.temperature, p.resolved_ref, p.commit
```

## With your model SDK or framework

The adapters turn a render into each library's own types. The library is only imported when
you import its adapter.

```python
# OpenAI: plain keyword arguments, no extra needed.
from promptfs.openai import chat_completion_args, responses_args
OpenAI().chat.completions.create(**chat_completion_args(p))

# LangChain: pip install "promptfs[langchain]"
from promptfs.langchain import prompt_runnable, to_messages
chain = prompt_runnable(client, "support/classifier") | ChatOpenAI(model="gpt-4o-mini")
chain.invoke({"user_input": msg})

# LlamaIndex: pip install "promptfs[llamaindex]"
from promptfs.llamaindex import to_chat_messages
llm.chat(to_chat_messages(p))
```

The prompt's `model`, `temperature` and `config` go into the OpenAI arguments as written. A
keyword you pass wins over the prompt: `chat_completion_args(p, temperature=0)`.
