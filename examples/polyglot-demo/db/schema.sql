CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT UNIQUE NOT NULL,
  created_at TIMESTAMPTZ DEFAULT now()
);

SELECT email, count(*) AS orders
FROM users u JOIN orders o ON o.user_id = u.id
GROUP BY email
ORDER BY orders DESC
LIMIT 10;
