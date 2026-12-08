sales <- data.frame(region = c("N", "S", "N"), amount = c(10, 20, 30))
aggregate(amount ~ region, data = sales, FUN = sum)
