function mean(xs::Vector{Float64})
    sum(xs) / length(xs)
end

println(mean([1.0, 2.0, 3.0]))
