local Player = {}
Player.__index = Player

function Player.new(name)
  return setmetatable({ name = name, hp = 100 }, Player)
end

function Player:hit(dmg)
  self.hp = math.max(0, self.hp - dmg)
end
