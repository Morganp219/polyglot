import { useState } from "react";

export function Counter({ start = 0 }: { start?: number }) {
  const [n, setN] = useState(start);
  return (
    <button className="counter" onClick={() => setN(n + 1)}>
      Clicked {n} times
    </button>
  );
}
