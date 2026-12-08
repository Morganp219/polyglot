import { readFile } from "node:fs/promises";

interface Task { id: number; title: string; done: boolean }

export class TodoList {
  private tasks: Task[] = [];

  add(title: string): Task {
    const task = { id: this.tasks.length + 1, title, done: false };
    this.tasks.push(task);
    return task;
  }

  get pending(): Task[] {
    return this.tasks.filter((t) => !t.done);
  }
}

async function load(path: string): Promise<Task[]> {
  return JSON.parse(await readFile(path, "utf8")) as Task[];
}

const list = new TodoList();
list.add("Write the editor");
console.log(`${list.pending.length} task(s) left`);
